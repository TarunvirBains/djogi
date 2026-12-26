//! `impl ::djogi::outbox::EventPayload` for `#[model(events)]` models.
//!
//! # What
//!
//! Every outbox emitter builds a row's payload through `EventPayload`, so
//! this one impl fixes the payload shape for single-row and batched events
//! alike.
//!
//! - A model that maps no field encrypted at rest delegates to the
//!   serialized-row payload: its `serde::Serialize` output minus the
//!   `#[field(outbox = "ignore")]` columns, as the outbox has always written.
//! - A model that maps a field encrypted at rest gets a positive projection
//!   enumerated here, at expansion: each storage column that is neither
//!   encrypted nor `outbox = "ignore"` — the framework columns included — is
//!   serialized on its own under its canonical column name, in declaration
//!   order. Encrypted columns are never read and the model's own
//!   `Serialize` impl is never invoked, so no serializer can alias, nest or
//!   echo a decrypted value into the payload; serde renames do not apply
//!   either, which is why the canonical column names do.
//!
//! # Why the projection is generated rather than filtered
//!
//! Stripping encrypted keys from a serialized row cannot prove the value is
//! gone: a serializer may write it under an allowed key, inside a nested
//! value, as a key, or into its error. Enumerating the publishable columns
//! from the storage records — the same records every bind and decode reads
//! — means the encrypted value is simply never touched.

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::ItemStruct;
use syn::spanned::Spanned;

use super::attrs::{FieldAttrs, ModelAttrs, PkStrategy};
use super::storage::StorageFields;

/// Emit the model's `EventPayload` impl, or nothing for a model without
/// `#[model(events)]` (or without a primary key, which has no `Model` impl
/// and emits no events).
///
/// `struct_item` is the post-injection struct `storage` was built from;
/// `field_attrs` is aligned with `storage.user()`.
pub fn expand(
    struct_item: &ItemStruct,
    model_attrs: &ModelAttrs,
    field_attrs: &[FieldAttrs],
    storage: &StorageFields,
) -> TokenStream {
    if !model_attrs.events || matches!(model_attrs.pk, PkStrategy::None) {
        return TokenStream::new();
    }
    let name = &struct_item.ident;
    let (impl_generics, ty_generics, where_clause) = struct_item.generics.split_for_impl();
    let body = if storage.has_encrypted() {
        projection_body(struct_item, field_attrs, storage)
    } else {
        quote! { ::djogi::__private::outbox::serialized_row(self) }
    };
    quote! {
        impl #impl_generics ::djogi::outbox::EventPayload for #name #ty_generics #where_clause {
            fn event_payload(
                &self,
            ) -> ::core::result::Result<::djogi::__private::serde_json::Value, ::djogi::DjogiError>
            {
                #body
            }
        }
    }
}

/// The column-by-column payload of a model that maps a field encrypted at
/// rest. Each `column` call is spanned on the field's type, so a type
/// without a `Serialize` impl is reported at its declaration.
fn projection_body(
    struct_item: &ItemStruct,
    field_attrs: &[FieldAttrs],
    storage: &StorageFields,
) -> TokenStream {
    let framework = storage.all().len() - storage.user().len();
    let columns = struct_item
        .fields
        .iter()
        .zip(storage.all())
        .enumerate()
        .filter_map(|(idx, (field, record))| {
            if record.codec().is_some() {
                return None;
            }
            let ignored = idx
                .checked_sub(framework)
                .and_then(|user| field_attrs.get(user))
                .is_some_and(|fa| fa.outbox.as_deref() == Some("ignore"));
            if ignored {
                return None;
            }
            let column = record.column.as_str();
            let ident = &record.ident;
            Some(quote_spanned! {field.ty.span()=>
                __djogi_payload.column(#column, &self.#ident)?;
            })
        });
    quote! {
        let mut __djogi_payload =
            <::djogi::__private::outbox::EventColumns as ::core::default::Default>::default();
        #(#columns)*
        ::core::result::Result::Ok(__djogi_payload.finish())
    }
}

#[cfg(test)]
mod tests {
    use proc_macro2::TokenStream;
    use quote::quote;

    /// The whitespace-free `EventPayload` impl of the expansion, if any.
    fn event_payload_impl(attr: TokenStream, item: TokenStream) -> Option<String> {
        let out: String = crate::model::expand(attr, item)
            .to_string()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(!out.contains("compile_error"), "{out}");
        let start = out.find("impl::djogi::outbox::EventPayloadfor")?;
        let rest = &out[start..];
        let end = rest.find("__djogi_payload.finish()").map_or_else(
            || rest.find("serialized_row(self)").expect("an impl body") + 20,
            |end| end + 24,
        );
        Some(rest[..end].to_string())
    }

    #[test]
    fn an_encrypted_events_model_projects_its_publishable_columns() {
        let body = event_payload_impl(
            quote! { table = "vault_events", pk = HeerId, no_default, events },
            quote! {
                pub struct VaultEvents {
                    pub label: String,
                    #[field(outbox = "ignore", rationale = "operator note")]
                    pub internal_note: String,
                    pub owner: Option<ForeignKey<Owner>>,
                    #[field(protected(
                        sensitivity = "secret",
                        rationale = "encrypted",
                        codec = "aes256_gcm_v1"
                    ))]
                    pub token: Option<String>,
                    pub r#type: String,
                }
            },
        )
        .expect("an events model implements EventPayload");
        let columns: Vec<&str> = body
            .match_indices("__djogi_payload.column(\"")
            .map(|(at, prefix)| {
                let rest = &body[at + prefix.len()..];
                &rest[..rest.find('"').expect("closing quote")]
            })
            .collect();
        assert_eq!(
            columns,
            ["id", "created_at", "updated_at", "label", "owner", "type"],
            "framework and plain columns, canonical names, declaration order: {body}"
        );
        assert!(body.contains("&self.r#type"), "{body}");
        assert!(
            !body.contains("token"),
            "encrypted column never read: {body}"
        );
        assert!(!body.contains("internal_note"), "{body}");
        assert!(!body.contains("serialized_row"), "{body}");
    }

    #[test]
    fn a_plain_events_model_keeps_the_serialized_row_payload() {
        let body = event_payload_impl(
            quote! { table = "plain_events", events },
            quote! { pub struct PlainEvents { pub label: String } },
        )
        .expect("an events model implements EventPayload");
        assert!(
            body.ends_with("::djogi::__private::outbox::serialized_row(self)"),
            "{body}"
        );
        assert!(!body.contains("__djogi_payload"), "{body}");
    }

    /// The event classification the expansion's `StorageModel` impl
    /// carries, which `EventPayload`'s seal follows from.
    fn event_classification(attr: TokenStream, item: TokenStream) -> &'static str {
        let out: String = crate::model::expand(attr, item)
            .to_string()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(!out.contains("compile_error"), "{out}");
        ["Publishes", "Silent"]
            .into_iter()
            .find(|class| {
                out.contains(&format!(
                    "typeEventClassification=::djogi::__private::event_classification::{class};"
                ))
            })
            .unwrap_or_else(|| panic!("no event classification: {out}"))
    }

    #[test]
    fn only_an_events_storage_owner_with_a_key_is_classified_as_publishing() {
        assert_eq!(
            event_classification(
                quote! { table = "loud_rows", events },
                quote! { pub struct LoudRows { pub label: String } },
            ),
            "Publishes"
        );
        assert_eq!(
            event_classification(
                quote! { table = "quiet_rows" },
                quote! { pub struct QuietRows { pub label: String } },
            ),
            "Silent"
        );
        // A proxy of an events owner publishes nothing of its own.
        assert_eq!(
            event_classification(
                quote! { table = "loud_rows", proxy_for = LoudRows },
                quote! { pub struct LoudRowsView { pub label: String } },
            ),
            "Silent"
        );
        // Without a primary key there is no `Model` impl and no payload.
        assert_eq!(
            event_classification(
                quote! { table = "keyless_rows", pk = None, events },
                quote! { pub struct KeylessRows { pub label: String } },
            ),
            "Silent"
        );
    }

    #[test]
    fn a_model_without_events_has_no_payload_impl() {
        assert!(
            event_payload_impl(
                quote! { table = "quiet_rows" },
                quote! { pub struct QuietRows { pub label: String } },
            )
            .is_none()
        );
    }
}
