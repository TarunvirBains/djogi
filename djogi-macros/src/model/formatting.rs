//! `Debug` and serialization for models that store a field encrypted at
//! rest.
//!
//! # What
//!
//! A model value holds every encrypted field decrypted, so the automatic
//! derives would copy the plaintext into log lines, panic messages, error
//! chains and JSON. For a model that maps a field with an at-rest codec
//! (`#[field(protected(codec = "..."))]`), `#[model]` therefore:
//!
//! - implements `Debug` itself, printing each encrypted field as
//!   `<redacted>` and every other field through its own `Debug`;
//! - rejects `#[derive(Debug)]`, which would print the plaintext (and would
//!   conflict with the generated impl);
//! - accepts `#[derive(Serialize)]` only when every encrypted field opts out
//!   of serialization with an unconditional `#[serde(skip)]` or
//!   `#[serde(skip_serializing)]`, so the derived impl — and any structure
//!   that serializes the model nested inside it — never carries the
//!   plaintext. Intentional plaintext export goes through an explicit DTO or
//!   a visage with a revealing presentation codec.
//!
//! Containers that format a model — `ReturningPair`, `JoinedRow`,
//! `PrefetchedRow`, resolved relation wrappers — delegate to the model's
//! `Debug`, so they inherit the redaction.
//!
//! Models with no encrypted field are untouched: no `Debug` impl is
//! generated and their derives are not inspected.
//!
//! # Attribute order
//!
//! Only derives listed after `#[model]` are visible to it. A derive placed
//! before `#[model]` expands on the struct as written — without the
//! injected `id` / `created_at` / `updated_at` columns — which is why
//! `#[model]` comes first everywhere in Djogi's documentation. A `Debug`
//! derive placed there conflicts with the generated impl and fails to
//! compile; a `Serialize` derive placed there is outside this check.

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::parse::ParseStream;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Attribute, ItemStruct, Meta, Path, Token};

use super::storage::StorageFields;

/// The marker printed in place of an encrypted field's value.
const REDACTED: &str = "<redacted>";

/// Reject the derives that would format or serialize a decrypted value of
/// a model that maps a field encrypted at rest. A no-op for other models.
///
/// # Errors
///
/// Every violation is reported, combined into one error:
///
/// - a `Debug` derive (spanned on the `Debug` path);
/// - for a `Serialize` derive, each encrypted field without an
///   unconditional `#[serde(skip)]` / `#[serde(skip_serializing)]`
///   (spanned on the field);
/// - a malformed `derive` or `cfg_attr` attribute (spanned on it).
///
/// `struct_item` must be the post-injection struct `storage` was built
/// from, so the two are aligned field for field.
pub fn validate_derives(struct_item: &ItemStruct, storage: &StorageFields) -> syn::Result<()> {
    if !storage.has_encrypted() {
        return Ok(());
    }
    let model = &struct_item.ident;
    let mut errors: Option<syn::Error> = None;
    let mut push = |error: syn::Error| match &mut errors {
        Some(all) => all.combine(error),
        None => errors = Some(error),
    };

    let mut derives = Vec::new();
    for attr in &struct_item.attrs {
        if let Err(error) = collect_derives(attr, &mut derives) {
            push(error);
        }
    }

    for path in derives.iter().filter(|path| last_segment_is(path, "Debug")) {
        push(syn::Error::new_spanned(
            path,
            format!(
                "`{model}` stores a field encrypted at rest, so `#[model]` implements \
                 `Debug` for it and prints encrypted fields as `{REDACTED}`; remove `Debug` \
                 from this derive"
            ),
        ));
    }

    if derives
        .iter()
        .any(|path| last_segment_is(path, "Serialize"))
    {
        for (field, record) in struct_item.fields.iter().zip(storage.all()) {
            if record.codec().is_none() || skips_serialization(&field.attrs) {
                continue;
            }
            let name = crate::syn_util::column_name_from_ident(&record.ident);
            push(syn::Error::new_spanned(
                &record.ident,
                format!(
                    "`{name}` is encrypted at rest, and `{model}` derives `Serialize`, which \
                     would serialize its decrypted value; add `#[serde(skip_serializing)]` to \
                     the field, or serialize an explicit DTO or a visage instead"
                ),
            ));
        }
    }

    match errors {
        Some(errors) => Err(errors),
        None => Ok(()),
    }
}

/// `impl Debug` for a model that maps a field encrypted at rest — the
/// fields in declaration order, framework columns first, each encrypted one
/// printed as `<redacted>` — or nothing for any other model.
///
/// A plain field is formatted through its own `Debug` impl; the call is
/// spanned on the field's type, so a type without one is reported at its
/// declaration.
pub fn emit_debug(struct_item: &ItemStruct, storage: &StorageFields) -> TokenStream {
    if !storage.has_encrypted() {
        return TokenStream::new();
    }
    let name = &struct_item.ident;
    let name_str = name.to_string();
    let (impl_generics, ty_generics, where_clause) = struct_item.generics.split_for_impl();
    let entries = struct_item
        .fields
        .iter()
        .zip(storage.all())
        .map(|(field, record)| {
            let label = crate::syn_util::column_name_from_ident(&record.ident);
            let ident = &record.ident;
            if record.codec().is_some() {
                quote! { .field(#label, &::core::format_args!(#REDACTED)) }
            } else {
                quote_spanned! {field.ty.span()=> .field(#label, &self.#ident) }
            }
        });
    quote! {
        impl #impl_generics ::core::fmt::Debug for #name #ty_generics #where_clause {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                f.debug_struct(#name_str)
                    #(#entries)*
                    .finish()
            }
        }
    }
}

/// `true` when the last segment of `path` is `name`: `Debug`,
/// `std::fmt::Debug` and `::core::fmt::Debug` all name the derive.
fn last_segment_is(path: &Path, name: &str) -> bool {
    path.segments
        .last()
        .is_some_and(|segment| segment.ident == name)
}

/// Collect the paths a `#[derive(...)]` attribute lists — including one
/// nested in `#[cfg_attr(predicate, ...)]`, whose derive applies whenever
/// the predicate holds.
fn collect_derives(attr: &Attribute, out: &mut Vec<Path>) -> syn::Result<()> {
    if attr.path().is_ident("derive") {
        let paths = attr.parse_args_with(Punctuated::<Path, Token![,]>::parse_terminated)?;
        out.extend(paths);
    } else if attr.path().is_ident("cfg_attr") {
        for meta in attr.parse_args_with(cfg_attr_metas)? {
            collect_derives_in_meta(&meta, out)?;
        }
    }
    Ok(())
}

/// [`collect_derives`] for one attribute inside a `cfg_attr` list.
fn collect_derives_in_meta(meta: &Meta, out: &mut Vec<Path>) -> syn::Result<()> {
    let Meta::List(list) = meta else {
        return Ok(());
    };
    if list.path.is_ident("derive") {
        let paths = list.parse_args_with(Punctuated::<Path, Token![,]>::parse_terminated)?;
        out.extend(paths);
    } else if list.path.is_ident("cfg_attr") {
        for nested in list.parse_args_with(cfg_attr_metas)? {
            collect_derives_in_meta(&nested, out)?;
        }
    }
    Ok(())
}

/// The attributes of `cfg_attr(predicate, attr, ...)`, after the predicate.
fn cfg_attr_metas(input: ParseStream<'_>) -> syn::Result<Vec<Meta>> {
    let _predicate: Meta = input.parse()?;
    let mut metas = Vec::new();
    while !input.is_empty() {
        input.parse::<Token![,]>()?;
        if input.is_empty() {
            break;
        }
        metas.push(input.parse()?);
    }
    Ok(metas)
}

/// `true` when the field carries an unconditional `#[serde(skip)]` or
/// `#[serde(skip_serializing)]`. A `#[serde(...)]` list that does not parse
/// as attribute metadata counts as no opt-out, so the field is reported
/// rather than assumed skipped.
fn skips_serialization(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("serde"))
        .filter_map(|attr| {
            attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .ok()
        })
        .flatten()
        .any(|meta| {
            matches!(&meta, Meta::Path(path)
                if path.is_ident("skip") || path.is_ident("skip_serializing"))
        })
}

#[cfg(test)]
mod tests {
    use proc_macro2::TokenStream;
    use quote::quote;

    /// The full `#[model]` expansion with whitespace removed.
    fn expand(item: TokenStream) -> String {
        crate::model::expand(quote! { table = "vaults", no_default }, item)
            .to_string()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    /// The diagnostics of an expansion that failed validation.
    fn errors(item: TokenStream) -> Vec<String> {
        let out = crate::model::expand(quote! { table = "vaults", no_default }, item).to_string();
        out.split("compile_error !")
            .skip(1)
            .map(|chunk| chunk.to_string())
            .collect()
    }

    fn encrypted(attrs: TokenStream, field_attrs: TokenStream) -> TokenStream {
        quote! {
            #attrs
            pub struct Vault {
                pub label: String,
                #field_attrs
                #[field(protected(
                    sensitivity = "secret",
                    rationale = "encrypted",
                    codec = "aes256_gcm_v1"
                ))]
                pub token: Option<String>,
                #[field(protected(
                    sensitivity = "secret",
                    rationale = "encrypted",
                    codec = "aes256_gcm_v1"
                ))]
                pub r#ref: String,
            }
        }
    }

    #[test]
    fn an_encrypted_model_gets_a_redacting_debug_impl() {
        let out = expand(encrypted(quote! { #[derive(Clone)] }, quote! {}));
        let start = out
            .find("impl::core::fmt::DebugforVault")
            .unwrap_or_else(|| panic!("generated Debug: {out}"));
        let debug = &out[start..];
        let debug = &debug[..debug.find(".finish()").expect("debug_struct is finished")];
        assert_eq!(
            debug,
            "impl::core::fmt::DebugforVault{fnfmt(&self,f:&mut::core::fmt::Formatter<'_>)\
             ->::core::fmt::Result{f.debug_struct(\"Vault\")\
             .field(\"id\",&self.id)\
             .field(\"created_at\",&self.created_at)\
             .field(\"updated_at\",&self.updated_at)\
             .field(\"label\",&self.label)\
             .field(\"token\",&::core::format_args!(\"<redacted>\"))\
             .field(\"ref\",&::core::format_args!(\"<redacted>\"))",
            "plain fields print their value, encrypted ones the marker, and a raw \
             identifier prints without its prefix"
        );
    }

    #[test]
    fn a_plain_model_gets_no_generated_debug() {
        let out = expand(quote! {
            #[derive(Debug, Clone)]
            pub struct Vault { pub label: String }
        });
        assert!(!out.contains("impl::core::fmt::DebugforVault"), "{out}");
        assert!(!out.contains("compile_error"), "{out}");
    }

    #[test]
    fn a_debug_derive_is_rejected_in_every_spelling() {
        for derive in [
            quote! { #[derive(Debug, Clone)] },
            quote! { #[derive(Clone, std::fmt::Debug)] },
            quote! { #[derive(Clone)] #[cfg_attr(test, derive(::core::fmt::Debug))] },
            quote! { #[cfg_attr(all(test, not(miri)), cfg_attr(test, derive(Debug)))] },
        ] {
            let rejected = errors(encrypted(derive.clone(), quote! {}));
            assert_eq!(rejected.len(), 1, "{derive}: {rejected:?}");
            assert!(
                rejected[0].contains("implements `Debug` for it and prints encrypted fields"),
                "{derive}: {rejected:?}"
            );
        }
    }

    #[test]
    fn a_serialize_derive_needs_every_encrypted_field_skipped() {
        let unskipped = errors(encrypted(
            quote! { #[derive(Clone, serde::Serialize)] },
            quote! {},
        ));
        assert_eq!(unskipped.len(), 2, "one per encrypted field: {unskipped:?}");
        assert!(
            unskipped[0].contains("`token` is encrypted at rest"),
            "{unskipped:?}"
        );
        assert!(
            unskipped[1].contains("`ref` is encrypted at rest"),
            "{unskipped:?}"
        );

        // A conditional skip does not cover an unconditional derive; an
        // unconditional one on the other field does.
        let conditional = errors(quote! {
            #[derive(Clone, Serialize)]
            pub struct Vault {
                pub label: String,
                #[serde(skip_serializing_if = "Option::is_none")]
                #[field(protected(
                    sensitivity = "secret",
                    rationale = "encrypted",
                    codec = "aes256_gcm_v1"
                ))]
                pub token: Option<String>,
                #[serde(skip)]
                #[field(protected(
                    sensitivity = "secret",
                    rationale = "encrypted",
                    codec = "aes256_gcm_v1"
                ))]
                pub r#ref: String,
            }
        });
        assert_eq!(conditional.len(), 1, "{conditional:?}");
        assert!(
            conditional[0].contains("`token` is encrypted at rest"),
            "{conditional:?}"
        );
    }

    #[test]
    fn skipped_encrypted_fields_satisfy_a_serialize_derive() {
        for skip in [
            quote! { #[serde(skip)] },
            quote! { #[serde(rename = "t", skip_serializing)] },
        ] {
            let out = expand(quote! {
                #[derive(Clone, Serialize, Deserialize)]
                #[serde(rename_all = "camelCase")]
                pub struct Vault {
                    pub label: String,
                    #skip
                    #[field(protected(
                        sensitivity = "secret",
                        rationale = "encrypted",
                        codec = "aes256_gcm_v1"
                    ))]
                    pub token: Option<String>,
                }
            });
            assert!(!out.contains("compile_error"), "{skip}: {out}");
            assert!(out.contains("impl::core::fmt::DebugforVault"), "{out}");
        }
    }
}
