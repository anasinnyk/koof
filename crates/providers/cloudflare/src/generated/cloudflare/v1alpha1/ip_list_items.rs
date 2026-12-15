//! This file is generated. Do not edit manually.
#![allow(clippy::pedantic)]
/// CRD schema of `spec.forProvider`: unions flattened for kube, then the
/// overlay's CEL validations.
fn for_provider_schema(schema: &mut schemars::Schema) {
    koof::schema::flatten_unions(schema);
    koof::schema::add_list_maps(
        schema,
        &[
            koof::schema::ListMap {
                field: "items",
                keys: &["ip"],
            },
        ],
    );
    koof::schema::add_validations(
        schema,
        &[
            koof::schema::Validation {
                rule: "self == oldSelf",
                message: "listRef is immutable",
                field: "listRef",
            },
            koof::schema::Validation {
                rule: "!has(oldSelf.listRef) || has(self.listRef)",
                message: "listRef cannot be removed once set",
                field: "",
            },
        ],
    );
}
/// `spec.forProvider`: the generated API fields plus references and
/// credentials.
#[derive(
    Clone,
    Debug,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema
)]
#[schemars(transform = for_provider_schema)]
pub struct IPListItemsForProviderSpec {
    #[serde(flatten)]
    pub fields: crate::generated::types::CloudflareV1alpha1IpListItemsForProvider,
    #[serde(rename = "listRef", default, skip_serializing_if = "Option::is_none")]
    pub list_ref: Option<koof::reference::ResourceReference>,
}
#[derive(
    kube::CustomResource,
    Clone,
    Debug,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema
)]
#[kube(
    group = "cloudflare.kube.nas1k.dev",
    version = "v1alpha1",
    kind = "IPListItems",
    plural = "iplistitems",
    namespaced,
    status = "IPListItemsStatus",
    printcolumn = "{\"jsonPath\":\".status.conditions[?(@.type==\\\"Ready\\\")].status\",\"name\":\"Ready\",\"type\":\"string\"}",
    printcolumn = "{\"jsonPath\":\".status.conditions[?(@.type==\\\"Synced\\\")].status\",\"name\":\"Synced\",\"type\":\"string\"}",
    printcolumn = "{\"jsonPath\":\".metadata.creationTimestamp\",\"name\":\"Age\",\"type\":\"date\"}"
)]
pub struct IPListItemsSpec {
    #[serde(rename = "forProvider")]
    pub for_provider: IPListItemsForProviderSpec,
    #[serde(flatten)]
    pub management: koof::managed::ManagedResourceSpec,
}
pub type IPListItemsStatus = koof::status::ManagedStatus<
    crate::generated::types::CloudflareV1alpha1IpListItemsAtProvider,
>;
fn api_resource() -> kube::api::ApiResource {
    kube::api::ApiResource::erase::<IPListItems>(&())
}
pub static DESCRIPTOR: koof::ResourceDescriptor = koof::ResourceDescriptor::new(
        "IPListItems",
        api_resource,
        "cloudflare.kube.nas1k.dev",
        true,
        koof::resource::ObserveDescriptor::new(
                koof::resource::OperationDescriptor::new()
                    .with_path_parameters(
                        &[
                            (
                                "account_id",
                                koof::resource::ValueExpr::RelatedIdentifier {
                                    via: &["list", "account"],
                                    name: "external_id",
                                },
                            ),
                            (
                                "list_id",
                                koof::resource::ValueExpr::RelatedIdentifier {
                                    via: &["list"],
                                    name: "external_id",
                                },
                            ),
                        ],
                    )
                    .with_response_path("/result"),
            )
            .with_into("items"),
    )
    .with_late_initialize(&["items"])
    .with_list_map_keys(&[("items", &["ip"])])
    .with_references(
        &[
            koof::resource::Reference::new(
                "list",
                "/spec/forProvider/listRef",
                &[&crate::generated::cloudflare::v1alpha1::ip_list::DESCRIPTOR],
            ),
        ],
    )
    .with_credentials(
        koof::resource::Credentials::new(
            koof::resource::CredentialSource::Related {
                via: &["list", "account"],
            },
            koof::resource::AuthScheme::Bearer,
        ),
    )
    .with_update(
        koof::resource::UpdateDescriptor::new(
            koof::resource::OperationDescriptor::new()
                .with_path_parameters(
                    &[
                        (
                            "account_id",
                            koof::resource::ValueExpr::RelatedIdentifier {
                                via: &["list", "account"],
                                name: "external_id",
                            },
                        ),
                        (
                            "list_id",
                            koof::resource::ValueExpr::RelatedIdentifier {
                                via: &["list"],
                                name: "external_id",
                            },
                        ),
                    ],
                ),
            koof::resource::RequestMapping::new("/spec/forProvider/items"),
        ),
    );
impl koof::ManagedResource for IPListItems {
    type AtProvider = crate::generated::types::CloudflareV1alpha1IpListItemsAtProvider;
    type Observe = crate::generated::operations::IpListItemsObserve;
    type Create = koof::http::Unsupported;
    type Update = crate::generated::operations::IpListItemsUpdate;
    type Delete = koof::http::Unsupported;
    type Connection = koof::http::Unsupported;
    type Merge = koof::http::Unsupported;
    fn descriptor() -> &'static koof::ResourceDescriptor {
        &DESCRIPTOR
    }
    fn status(&self) -> Option<&koof::status::ManagedStatus<Self::AtProvider>> {
        self.status.as_ref()
    }
    fn management(&self) -> &koof::managed::ManagedResourceSpec {
        &self.spec.management
    }
}
