pub mod conditions;
pub mod connection;
mod context;
pub mod create_state;
pub mod drift;
pub mod external_name;
pub mod finalizer;
pub mod late_init;
pub mod policy;
pub mod status;
mod usage;

pub use context::{
    Activity, Attempts, Backoff, ControllerContext, DEFAULT_FIELD_MANAGER,
    DEFAULT_RECONCILE_TIMEOUT, DEFAULT_RESYNC, SyncTracker,
};

use crate::{
    error::ReconcileError,
    external::{
        self,
        resolve::{Node, with_item_references},
    },
    resource::{EXTERNAL_NAME, ManagedResource},
    retry::{self, RetryPolicy},
};
use conditions::ConditionSpec;
use create_state::CreateState;
use drift::drift;
use futures::{StreamExt as _, TryStreamExt as _};
use kube::runtime::{
    Controller, Predicate as _, PredicateConfig, WatchStreamExt as _,
    controller::Action,
    events::{Event, EventType},
    predicates,
    reflector::{self, ObjectRef, Store},
    watcher,
};
use policy::{Action as PolicyAction, State};
use status::{record_failure, set_conditions, update_status};
use std::{sync::Arc, time::Duration};
use tracing::Instrument as _;

const MISSING: Duration = Duration::from_secs(30);
const WAITING: Duration = Duration::from_secs(15);
const CONFIRM: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(20);
const DELETE_RETRY: Duration = Duration::from_mins(1);
const ORPHANED: &str = "External resource kept (orphaned)";
const NOT_DELETABLE: &str = "External resource kept: the API has no delete operation";
fn reconcile_retry(resync: Duration) -> RetryPolicy {
    RetryPolicy {
        base: Duration::from_secs(5).min(resync),
        max: resync,
        attempts: None,
        waiting: Some(WAITING),
        permanent: Some(resync),
    }
}

/// Observes the external resource and records the result in the status. On failure
/// records `Synced=False` and a warning event before returning the error.
///
/// # Errors
///
/// See [`external::observe`] and [`update_status`].
pub async fn reconcile<R: ManagedResource>(
    resource: Arc<R>,
    context: Arc<ControllerContext>,
) -> Result<Action, ReconcileError> {
    let span = tracing::info_span!(
        "reconcile",
        group = R::descriptor().group,
        kind = R::descriptor().kind,
        namespace = kube::ResourceExt::namespace(resource.as_ref()).unwrap_or_default(),
        name = kube::ResourceExt::name_any(resource.as_ref()),
        generation = resource.meta().generation,
    );
    async {
        let started = std::time::Instant::now();
        let result = reconcile_inner(resource.as_ref(), &context).await;
        context.metrics.reconciled(
            R::descriptor().group_kind(),
            if result.is_ok() { "success" } else { "error" },
            started.elapsed(),
        );
        match result {
            Ok(action) => {
                context.backoff.succeeded(&object_key(resource.as_ref()));
                Ok(action)
            }
            Err(error) => {
                let message = crate::error::chain(&error);
                tracing::warn!(error = message, failure = ?retry::classify(&error), "reconcile failed");
                if let Err(status_error) = record_failure(&context, resource.as_ref(), &error).await
                {
                    tracing::warn!(
                        error = crate::error::chain(&status_error),
                        "cannot record failure in status"
                    );
                }
                publish(
                    &context,
                    resource.as_ref(),
                    EventType::Warning,
                    "ReconcileError",
                    &message,
                )
                .await;
                Err(error)
            }
        }
    }
    .instrument(span)
    .await
}

async fn reconcile_inner<R: ManagedResource>(
    resource: &R,
    context: &ControllerContext,
) -> Result<Action, ReconcileError> {
    let deleting = resource.meta().deletion_timestamp.is_some();
    let ensured;
    let resource = if deleting {
        resource
    } else {
        ensured = finalizer::ensure(&context.kube_client, resource).await?;
        &ensured
    };
    if deleting {
        let dependents = usage::dependents(context, resource).await?;
        if !dependents.is_empty() {
            return in_use(context, resource, &dependents).await;
        }
    }
    if deleting && R::descriptor().delete.is_none() {
        return release(context, resource, Some(NOT_DELETABLE)).await;
    }
    if deleting && policy::orphans_on_delete(resource.management()) {
        return release(context, resource, Some(ORPHANED)).await;
    }

    let observation = external::observe(context, resource).await?;
    let owned;
    let resource = if observation.exists
        && !deleting
        && let Some(updated) = own_external_name(context, resource).await?
    {
        owned = updated;
        &owned
    } else {
        resource
    };
    let key = object_key(resource);
    let (drifted_fields, known_drift) =
        drifted(context, resource, &observation, deleting, &key).await?;
    let decision = policy::decide(
        State {
            exists: observation.exists,
            up_to_date: drifted_fields.is_empty() || known_drift,
            deleting,
        },
        resource.management(),
    )?;
    tracing::debug!(?decision, ?drifted_fields, "decided");
    if !drifted_fields.is_empty() {
        context.metrics.drift_detected(R::descriptor().group_kind());
    }

    if decision.late_initialize
        && let Some(observed) = &observation.at_provider
        && late_initialize(context, resource, observed).await?
    {
        return Ok(Action::requeue(CONFIRM));
    }

    match decision.action {
        PolicyAction::None => {}
        PolicyAction::Delete if context.attempts.delete_pending(&key, DELETE_RETRY) => {
            tracing::debug!("delete sent recently; waiting for the external resource to go");
            return Ok(Action::requeue(WAITING));
        }
        PolicyAction::Delete => return delete_external(context, resource).await,
        PolicyAction::Finalize => return finalize(context, resource, observation.exists).await,
        PolicyAction::Create if R::descriptor().create.is_some() => {
            return create_external(context, resource).await;
        }
        PolicyAction::Create => {
            tracing::debug!("external resource missing and the API has no create operation");
        }
        PolicyAction::Update if R::descriptor().update.is_some() => {
            return update_external(context, resource, &drifted_fields).await;
        }
        PolicyAction::Update => {
            tracing::debug!(
                ?drifted_fields,
                "drift detected but the API has no update operation"
            );
        }
    }

    if !deleting && let Some(observed) = &observation.at_provider {
        write_connection_secret(context, resource, observed, true).await?;
    }
    let change = update_status(context, resource, &observation).await?;
    if change.became_ready {
        publish(
            context,
            resource,
            EventType::Normal,
            "Available",
            "External resource is available",
        )
        .await;
    }

    Ok(Action::requeue(jitter(if observation.exists {
        context.resync
    } else {
        MISSING
    })))
}

async fn drifted<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
    observation: &external::Observation,
    deleting: bool,
    key: &str,
) -> Result<(Vec<String>, bool), ReconcileError> {
    if !observation.exists || deleting {
        return Ok((Vec::new(), false));
    }
    let node = desired(context, resource).await?;
    let fields = drift(&node, observation);
    log_drift::<R>(&node, observation, &fields);
    let known = !fields.is_empty()
        && context
            .attempts
            .known_drift(key, resource.meta().generation, &fields);
    if known {
        tracing::debug!(
            drifted_fields = ?fields,
            "drift persisted after the last update; not updating again"
        );
    }
    Ok((fields, known))
}

async fn own_external_name<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
) -> Result<Option<R>, ReconcileError> {
    let updated =
        external_name::own(&context.kube_client, resource, &context.field_manager).await?;
    if updated.is_some() {
        tracing::info!(
            field_manager = context.field_manager,
            "took co-ownership of the external name"
        );
        context
            .metrics
            .action(R::descriptor().group_kind(), "external_name_owned");
    }
    Ok(updated)
}

async fn late_initialize<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
    observed: &serde_json::Value,
) -> Result<bool, ReconcileError> {
    let fields = late_init::candidates(resource, observed)?;
    if fields.is_empty() {
        return Ok(false);
    }
    late_init::apply(&context.kube_client, resource, &fields).await?;
    let names: Vec<&str> = fields.keys().map(String::as_str).collect();
    tracing::info!(fields = ?names, "late-initialized");
    context
        .metrics
        .late_initialized(R::descriptor().group_kind());
    publish(
        context,
        resource,
        EventType::Normal,
        "LateInitialized",
        &format!("Filled from the provider: {}", names.join(", ")),
    )
    .await;
    Ok(true)
}

async fn delete_external<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
) -> Result<Action, ReconcileError> {
    let existed = external::delete(context, resource).await?;
    context.attempts.deleted(&object_key(resource));
    tracing::info!(existed, "external resource deleted");
    context
        .metrics
        .action(R::descriptor().group_kind(), "deleted");
    set_conditions(
        context,
        resource,
        vec![
            ConditionSpec::deleting(),
            ConditionSpec::reconcile_success(),
        ],
    )
    .await?;
    publish(
        context,
        resource,
        EventType::Normal,
        "Deleted",
        "External resource deleted",
    )
    .await;
    Ok(Action::requeue(CONFIRM))
}

async fn in_use<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
    dependents: &[String],
) -> Result<Action, ReconcileError> {
    let message = format!(
        "Deletion waits until these resources are deleted: {}",
        dependents.join(", ")
    );
    tracing::info!(?dependents, "deletion blocked by dependents");
    set_conditions(
        context,
        resource,
        vec![
            ConditionSpec::in_use(message.clone()),
            ConditionSpec::reconcile_success(),
        ],
    )
    .await?;
    publish(context, resource, EventType::Normal, "InUse", &message).await;
    Ok(Action::requeue(WAITING))
}

async fn release<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
    orphaned: Option<&str>,
) -> Result<Action, ReconcileError> {
    if let Some(note) = orphaned {
        tracing::info!("external resource orphaned");
        context
            .metrics
            .action(R::descriptor().group_kind(), "orphaned");
        publish(context, resource, EventType::Normal, "Orphaned", note).await;
    }
    finalizer::remove(&context.kube_client, resource).await?;
    let key = object_key(resource);
    context.attempts.forget(&key);
    context
        .metrics
        .object_state(&key, R::descriptor().group_kind(), None);
    Ok(Action::await_change())
}

async fn desired<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
) -> Result<Node, ReconcileError> {
    Ok(with_item_references(&context.kube_client, &Node::of(resource)?).await?)
}

/// Logs the desired and observed value of each drifted field at debug level. The
/// observed value is taken from the status type, which leaves out sensitive fields.
fn log_drift<R: ManagedResource>(
    node: &Node,
    observation: &external::Observation,
    fields: &[String],
) {
    if fields.is_empty() || !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let public = observation
        .at_provider
        .clone()
        .and_then(|observed| serde_json::from_value::<R::AtProvider>(observed).ok())
        .and_then(|typed| serde_json::to_value(typed).ok());
    for field in fields {
        let pointer = format!("/{}", field.replace('.', "/"));
        let desired = node.value.pointer(&format!("/spec/forProvider{pointer}"));
        let observed = public
            .as_ref()
            .and_then(|observed| observed.pointer(&pointer));
        tracing::debug!(field, ?desired, ?observed, "drift");
    }
}

async fn update_external<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
    drifted_fields: &[String],
) -> Result<Action, ReconcileError> {
    external::update(context, resource).await?;
    tracing::info!(?drifted_fields, "external resource updated");
    context
        .metrics
        .action(R::descriptor().group_kind(), "updated");
    publish(
        context,
        resource,
        EventType::Normal,
        "Updated",
        &format!("External resource updated: {}", drifted_fields.join(", ")),
    )
    .await;

    let observation = external::observe(context, resource).await?;
    let remaining = drift(&desired(context, resource).await?, &observation);
    context.attempts.drift_persisted(
        &object_key(resource),
        resource.meta().generation,
        remaining.clone(),
    );
    if !remaining.is_empty() {
        tracing::warn!(?remaining, "drift persists after update");
        publish(
            context,
            resource,
            EventType::Warning,
            "DriftPersists",
            &format!(
                "Fields still differ after update (normalised or ignored by the API): {}",
                remaining.join(", ")
            ),
        )
        .await;
    }
    if let Some(observed) = &observation.at_provider {
        write_connection_secret(context, resource, observed, true).await?;
    }
    update_status(context, resource, &observation).await?;
    Ok(Action::requeue(jitter(context.resync)))
}

async fn write_connection_secret<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
    external: &serde_json::Value,
    read_connection: bool,
) -> Result<(), ReconcileError> {
    let descriptor = R::descriptor();
    let mut details = connection::details(descriptor.connection_secret, external);
    if read_connection
        && let Some(operation) = &descriptor.connection
        && connection::requested(resource)?
        && let Some(response) = external::connection(context, resource).await?
    {
        details.extend(connection::details(operation.details, &response));
    }
    if connection::write(
        &context.kube_client,
        &context.field_manager,
        resource,
        &details,
    )
    .await?
    {
        let keys: Vec<&str> = details.keys().map(String::as_str).collect();
        tracing::info!(?keys, "connection secret written");
    }
    Ok(())
}

fn jitter(duration: Duration) -> Duration {
    use std::hash::{BuildHasher as _, Hasher as _};
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let permille = u32::try_from(random % 201).unwrap_or(100);
    duration.mul_f64(0.9 + f64::from(permille) / 1000.0)
}

async fn finalize<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
    exists: bool,
) -> Result<Action, ReconcileError> {
    if exists {
        return release(context, resource, Some(ORPHANED)).await;
    }
    refuse_while_create_pending(resource)?;
    release(context, resource, None).await
}

fn refuse_while_create_pending<R: ManagedResource>(resource: &R) -> Result<(), ReconcileError> {
    if CreateState::of(resource).is_incomplete() {
        let descriptor = R::descriptor();
        return Err(ReconcileError::CreatePending {
            pending: descriptor.annotation(create_state::CREATE_PENDING),
            external_name: descriptor.annotation(EXTERNAL_NAME),
        });
    }
    Ok(())
}

async fn create_external<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
) -> Result<Action, ReconcileError> {
    refuse_while_create_pending(resource)?;
    let state = CreateState::of(resource);
    if state.recently_succeeded(k8s_openapi::jiff::Timestamp::now()) {
        tracing::debug!("created recently and not visible yet; waiting");
        set_conditions(
            context,
            resource,
            vec![
                ConditionSpec::creating(),
                ConditionSpec::reconcile_success(),
            ],
        )
        .await?;
        return Ok(Action::requeue(CONFIRM));
    }

    let created = external::create(context, resource).await?;
    let external_name = created.external_name;
    tracing::info!(%external_name, "external resource created");
    context
        .metrics
        .action(R::descriptor().group_kind(), "created");
    publish(
        context,
        resource,
        EventType::Normal,
        "Created",
        &format!("External resource created: {external_name}"),
    )
    .await;
    if let Some(created) = &created.resource {
        write_connection_secret(context, resource, created, false)
            .await
            .map_err(|source| ReconcileError::ConnectionSecretAfterCreate {
                external_name,
                source: Box::new(source),
            })?;
    }
    Ok(Action::requeue(CONFIRM))
}

/// [`reconcile`], abandoned with [`ReconcileError::Timeout`] after
/// `context.reconcile_timeout`: a request that never answers (the Kubernetes client
/// has no read timeout) would otherwise keep the object from ever being reconciled
/// again.
///
/// # Errors
///
/// See [`reconcile`].
pub async fn reconcile_bounded<R: ManagedResource>(
    resource: Arc<R>,
    context: Arc<ControllerContext>,
) -> Result<Action, ReconcileError> {
    let key = object_key(resource.as_ref());
    context.activity.touched(&key);
    let limit = context.reconcile_timeout;
    let result = bounded(reconcile::<R>(resource, context.clone()), limit).await;
    context.activity.touched(&key);
    result
}

async fn bounded(
    reconcile: impl Future<Output = Result<Action, ReconcileError>>,
    limit: Duration,
) -> Result<Action, ReconcileError> {
    tokio::time::timeout(limit, reconcile)
        .await
        .unwrap_or_else(|_| {
            tracing::warn!(?limit, "reconcile timed out; retrying");
            Err(ReconcileError::Timeout(limit))
        })
}

/// Every `context.resync`, the objects in `store` without a reconcile for twice
/// that long: their scheduled retry got lost, so they are reconciled again.
fn idle_objects<R: ManagedResource>(
    store: Store<R>,
    context: Arc<ControllerContext>,
) -> impl futures::Stream<Item = ObjectRef<R>> + Send + 'static {
    let interval = context.resync;
    futures::stream::unfold((), move |()| async move {
        tokio::time::sleep(interval).await;
        Some(((), ()))
    })
    .flat_map(move |()| {
        let objects: std::collections::HashMap<String, Arc<R>> = store
            .state()
            .into_iter()
            .map(|object| (object_key(object.as_ref()), object))
            .collect();
        let idle = context
            .activity
            .idle(objects.keys().cloned().collect(), interval.saturating_mul(2));
        if !idle.is_empty() {
            tracing::info!(resource = %R::descriptor().group_kind(), objects = ?idle, "reconciling objects idle for too long");
        }
        futures::stream::iter(
            idle.into_iter()
                .filter_map(|key| objects.get(&key).map(|object| ObjectRef::from_obj(object.as_ref())))
                .collect::<Vec<_>>(),
        )
    })
}

#[allow(clippy::needless_pass_by_value)]
#[must_use]
pub fn error_policy<R: ManagedResource>(
    resource: Arc<R>,
    error: &ReconcileError,
    context: Arc<ControllerContext>,
) -> Action {
    let attempts = context.backoff.failed(&object_key(resource.as_ref()));
    let delay = jitter(
        reconcile_retry(context.resync)
            .delay(retry::classify(error), attempts)
            .unwrap_or(context.resync),
    );
    tracing::debug!(attempts, ?delay, "requeue after failure");
    Action::requeue(delay)
}

pub(crate) fn object_key<R: ManagedResource>(resource: &R) -> String {
    format!(
        "{}/{}/{}",
        R::descriptor().group_kind(),
        kube::ResourceExt::namespace(resource).unwrap_or_default(),
        kube::ResourceExt::name_any(resource)
    )
}

async fn publish<R: ManagedResource>(
    context: &ControllerContext,
    resource: &R,
    type_: EventType,
    reason: &str,
    note: &str,
) {
    let event = Event {
        type_,
        reason: reason.to_owned(),
        note: Some(conditions::truncate(note.to_owned())),
        action: "Reconcile".to_owned(),
        secondary: None,
    };
    if let Err(error) = context
        .recorder
        .publish(&event, &resource.object_ref(&()))
        .await
    {
        tracing::debug!(%error, "cannot publish event");
    }
}

pub async fn run<R: ManagedResource>(
    context: Arc<ControllerContext>,
    stopped: tokio::sync::watch::Receiver<bool>,
) {
    let stopping = move |grace: Duration| {
        let mut stopped = stopped.clone();
        async move {
            let _ = stopped.wait_for(|stopped| *stopped).await;
            tokio::time::sleep(grace).await;
        }
    };
    let kind = R::descriptor().group_kind();
    let api = kube::Api::<R>::all(context.kube_client.clone());
    tracing::info!(resource = %kind, "starting controller");

    let external_name_key = R::descriptor().annotation(EXTERNAL_NAME);
    let external_name = move |resource: &R| {
        kube::ResourceExt::annotations(resource)
            .get(&external_name_key)
            .map(|name| {
                let mut hasher = std::hash::DefaultHasher::new();
                std::hash::Hash::hash(name, &mut hasher);
                std::hash::Hasher::finish(&hasher)
            })
    };
    let deleting = |resource: &R| resource.meta().deletion_timestamp.as_ref().map(|_| 1_u64);
    let (reader, writer) = reflector::store();
    let sync_context = context.clone();
    let stream = watcher(api, watcher::Config::default())
        .default_backoff()
        .reflect(writer)
        .inspect_ok(move |event| {
            if matches!(event, watcher::Event::InitDone) {
                sync_context.synced.mark(kind);
            }
        })
        .applied_objects()
        .predicate_filter(
            predicates::generation
                .combine(external_name)
                .combine(predicates::finalizers)
                .combine(deleting),
            PredicateConfig::default(),
        );

    let config = kube::runtime::controller::Config::default().concurrency(context.concurrency);
    let idle = idle_objects(reader.clone(), context.clone());
    let controller = Controller::for_stream(stream, reader)
        .with_config(config)
        .reconcile_on(idle)
        .graceful_shutdown_on(stopping(Duration::ZERO))
        .run(reconcile_bounded::<R>, error_policy::<R>, context)
        .for_each(|result| async move {
            match result {
                Err(kube::runtime::controller::Error::ReconcilerFailed(..)) | Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        resource = %kind,
                        error = crate::error::chain(&error),
                        "controller error"
                    );
                }
            }
        });
    tokio::select! {
        () = controller => {}
        () = stopping(SHUTDOWN_GRACE) => {
            tracing::warn!(resource = %kind, "controller did not stop in time; aborting");
        }
    }
}

#[cfg(test)]
#[cfg(feature = "fake")]
mod tests;
