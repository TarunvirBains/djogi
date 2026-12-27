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
//! - owns the model's serialization. With `#[model(serialize)]` it derives
//!   serde's `Serialize` itself, through `::djogi::__private::serde`, with
//!   `#[serde(skip_serializing)]` on every encrypted field, so the derived
//!   impl — and any structure that serializes the model nested inside it —
//!   never carries the plaintext, and any other `Serialize` impl conflicts
//!   with it. Without the flag the model may not implement `Serialize` at
//!   all: a constant evaluated at compile time fails the build when it
//!   does, whatever produced the impl — a derive under any name, placed
//!   before or after `#[model]`, or a hand-written impl. A proc macro
//!   cannot tell which derive a path names, so the exclusion is decided by
//!   the type's impls, not by spelling. `#[model(serialize_insecurely)]`
//!   lifts the exclusion for a hand-written impl the adopter vouches for.
//!   Intentional plaintext export goes through an explicit DTO or a visage
//!   with a revealing presentation codec.
//!
//! Containers that format a model — `ReturningPair`, `JoinedRow`,
//! `PrefetchedRow`, resolved relation wrappers — delegate to the model's
//! `Debug`, so they inherit the redaction.
//!
//! Models with no encrypted field are untouched: no `Debug` impl is
//! generated and their derives are not inspected. `#[model(serialize)]`
//! derives `Serialize` for them too.
//!
//! # Attribute order
//!
//! Only derives listed after `#[model]` are visible to it. A derive placed
//! before `#[model]` expands on the struct as written — without the
//! injected `id` / `created_at` / `updated_at` columns — which is why
//! `#[model]` comes first everywhere in Djogi's documentation. A `Debug`
//! derive placed there conflicts with the generated impl and fails to
//! compile; a `Serialize` derive placed there trips the compile-time
//! exclusion (or, with `serialize`, conflicts with the derived impl).

use proc_macro2::{Span, TokenStream};
use quote::{quote, quote_spanned};
use syn::parse::ParseStream;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Attribute, ItemStruct, Meta, Path, Token, parse_quote};

use super::attrs::{FieldAttrs, ModelAttrs};
use super::storage::StorageFields;

/// The marker printed in place of an encrypted field's value.
const REDACTED: &str = "<redacted>";

/// Reject a `Debug` derive on a model that maps a field encrypted at rest.
/// A no-op for other models.
///
/// # Errors
///
/// Every violation is reported, combined into one error: a `Debug` derive
/// (spanned on the `Debug` path) and a malformed `derive` or `cfg_attr`
/// attribute (spanned on it).
///
/// `struct_item` must be the post-injection struct `storage` was built
/// from, so the two are aligned field for field.
pub fn validate_derives(struct_item: &ItemStruct, storage: &StorageFields) -> syn::Result<()> {
    if !storage.has_encrypted() {
        return Ok(());
    }
    let model = &struct_item.ident;
    let mut errors = Errors::default();
    let derives = errors.derives(&struct_item.attrs);
    for path in derives.iter().filter(|path| last_segment_is(path, "Debug")) {
        errors.push(syn::Error::new_spanned(
            path,
            format!(
                "`{model}` stores a field encrypted at rest, so `#[model]` implements \
                 `Debug` for it and prints encrypted fields as `{REDACTED}`; remove `Debug` \
                 from this derive"
            ),
        ));
    }
    errors.finish()
}

/// Settle how the model may be serialized, before the framework columns are
/// injected, and return the compile-time check that excludes independent
/// `Serialize` impls (empty when no check applies).
///
/// - `#[model(serialize)]` adds `#[derive(::djogi::__private::serde::Serialize)]`
///   and `#[serde(crate = "::djogi::__private::serde")]` ahead of the
///   struct's other attributes, and `#[serde(skip_serializing)]` to every
///   encrypted field that does not already skip serialization
///   unconditionally. Any other `Serialize` impl then conflicts with the
///   derived one.
/// - A model with an encrypted field and neither flag may not implement
///   `Serialize`: the returned constant fails the build if it does.
/// - `#[model(serialize_insecurely)]` adds and checks nothing.
///
/// `field_attrs` is aligned with the struct's (user) fields.
///
/// # Errors
///
/// Every violation, combined:
///
/// - `serialize_insecurely` on a model with no encrypted field;
/// - a visible `Serialize` derive (any spelling whose last segment is
///   `Serialize`) on a model with an encrypted field and without
///   `serialize_insecurely`, or on any model with `serialize`;
/// - with `serialize`, a container `#[serde(into = ...)]` (it serializes a
///   converted value the field skips do not shape), `remote` (it targets
///   another type) or `crate` (`#[model]` sets the path itself);
/// - a malformed `derive`, `cfg_attr` or container `serde` attribute.
pub fn prepare_serialization(
    struct_item: &mut ItemStruct,
    model_attrs: &ModelAttrs,
    field_attrs: &[FieldAttrs],
    model_attr_tokens: &TokenStream,
) -> syn::Result<TokenStream> {
    let model = struct_item.ident.clone();
    let encrypted: Vec<bool> = field_attrs
        .iter()
        .map(|fa| fa.protected.as_ref().is_some_and(|p| p.codec.is_some()))
        .collect();
    let has_encrypted = encrypted.iter().any(|e| *e);
    let mut errors = Errors::default();

    if model_attrs.serialize_insecurely && !has_encrypted {
        errors.push(syn::Error::new(
            model_attr_key_span(model_attr_tokens, "serialize_insecurely")
                .unwrap_or_else(|| model.span()),
            format!(
                "`serialize_insecurely` lifts the `Serialize` exclusion for a model that stores \
                 a field encrypted at rest, and `{model}` stores none; remove it"
            ),
        ));
    }

    let derives = errors.derives(&struct_item.attrs);
    let serialize_derives = derives
        .iter()
        .filter(|path| last_segment_is(path, "Serialize"));
    if model_attrs.serialize {
        for path in serialize_derives {
            errors.push(syn::Error::new_spanned(
                path,
                format!(
                    "`#[model(serialize)]` derives `Serialize` for `{model}`; remove `Serialize` \
                     from this derive"
                ),
            ));
        }
        for (key, why) in [
            (
                "into",
                "serializes a converted value the skipped fields do not shape",
            ),
            ("remote", "derives the impl of another type"),
            ("crate", "is set by `#[model(serialize)]` itself"),
        ] {
            for span in errors.container_serde_keys(&struct_item.attrs, key) {
                errors.push(syn::Error::new(
                    span,
                    format!(
                        "`#[serde({key} = ...)]` cannot be combined with `#[model(serialize)]`: \
                         it {why}"
                    ),
                ));
            }
        }
    } else if has_encrypted && !model_attrs.serialize_insecurely {
        for path in serialize_derives {
            errors.push(syn::Error::new_spanned(
                path,
                format!(
                    "`{model}` stores a field encrypted at rest, so its `Serialize` impl comes \
                     from `#[model(serialize)]`, which derives it with the encrypted fields \
                     skipped; remove `Serialize` from this derive and add `serialize` to \
                     `#[model(...)]`"
                ),
            ));
        }
    }
    errors.finish()?;

    if model_attrs.serialize {
        struct_item.attrs.insert(
            0,
            parse_quote!(#[serde(crate = "::djogi::__private::serde")]),
        );
        struct_item.attrs.insert(
            0,
            parse_quote!(#[derive(::djogi::__private::serde::Serialize)]),
        );
        for (field, encrypted) in struct_item.fields.iter_mut().zip(&encrypted) {
            if *encrypted && !skips_serialization(&field.attrs) {
                field.attrs.push(parse_quote!(#[serde(skip_serializing)]));
            }
        }
        return Ok(TokenStream::new());
    }
    if !has_encrypted || model_attrs.serialize_insecurely {
        return Ok(TokenStream::new());
    }
    let message = format!(
        "`{model}` stores a field encrypted at rest and implements `Serialize`, which could \
         serialize the decrypted values; derive it with `#[model(serialize)]`, which skips the \
         encrypted fields, or — for a hand-written impl that excludes them — declare \
         `#[model(serialize_insecurely)]`"
    );
    Ok(quote_spanned! {model.span()=>
        const _: () = {
            #[allow(unused_imports)]
            use ::djogi::__private::serialize_probe::Fallback as _;
            if ::djogi::__private::serialize_probe::Probe::<#model>::IMPLEMENTS {
                ::core::panic!(#message);
            }
        };
    })
}

/// Accumulates every diagnostic of a validation pass.
#[derive(Default)]
struct Errors(Option<syn::Error>);

impl Errors {
    fn push(&mut self, error: syn::Error) {
        match &mut self.0 {
            Some(all) => all.combine(error),
            None => self.0 = Some(error),
        }
    }

    /// The paths every `derive` among `attrs` lists, reporting a malformed
    /// attribute instead.
    fn derives(&mut self, attrs: &[Attribute]) -> Vec<Path> {
        let mut out = Vec::new();
        for attr in attrs {
            if let Err(error) = collect_derives(attr, &mut out) {
                self.push(error);
            }
        }
        out
    }

    /// The spans of every container `#[serde(key ...)]` entry among `attrs`
    /// — including one nested in `cfg_attr` — reporting a malformed list.
    fn container_serde_keys(&mut self, attrs: &[Attribute], key: &str) -> Vec<Span> {
        let mut out = Vec::new();
        for attr in attrs {
            let metas = if attr.path().is_ident("serde") {
                attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                    .map(|metas| metas.into_iter().collect::<Vec<_>>())
            } else if attr.path().is_ident("cfg_attr") {
                attr.parse_args_with(cfg_attr_metas).map(|metas| {
                    metas
                        .iter()
                        .filter_map(|meta| match meta {
                            Meta::List(list) if list.path.is_ident("serde") => list
                                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                                .ok(),
                            _ => None,
                        })
                        .flatten()
                        .collect()
                })
            } else {
                continue;
            };
            match metas {
                Ok(metas) => out.extend(
                    metas
                        .iter()
                        .filter(|meta| meta.path().is_ident(key))
                        .map(|meta| meta.path().span()),
                ),
                Err(error) => self.push(error),
            }
        }
        out
    }

    fn finish(self) -> syn::Result<()> {
        match self.0 {
            Some(errors) => Err(errors),
            None => Ok(()),
        }
    }
}

/// The span of the bare `key` flag inside the `#[model(...)]` arguments.
fn model_attr_key_span(model_attr_tokens: &TokenStream, key: &str) -> Option<Span> {
    syn::parse::Parser::parse2(
        Punctuated::<Meta, Token![,]>::parse_terminated,
        model_attr_tokens.clone(),
    )
    .ok()?
    .into_iter()
    .find(|meta| meta.path().is_ident(key))
    .map(|meta| meta.path().span())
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
pub(super) fn last_segment_is(path: &Path, name: &str) -> bool {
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

    /// The expansion under `attr` with whitespace removed.
    fn expand_with(attr: TokenStream, item: TokenStream) -> String {
        crate::model::expand(attr, item)
            .to_string()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    /// The diagnostics of an expansion under `attr`.
    fn errors_with(attr: TokenStream, item: TokenStream) -> Vec<String> {
        crate::model::expand(attr, item)
            .to_string()
            .split("compile_error !")
            .skip(1)
            .map(|chunk| chunk.to_string())
            .collect()
    }

    const PROBE: &str = "::djogi::__private::serialize_probe::Probe::<Vault>::IMPLEMENTS";

    #[test]
    fn a_visible_serialize_derive_is_rejected_on_an_encrypted_model_in_every_spelling() {
        for derive in [
            quote! { #[derive(Clone, Serialize)] },
            quote! { #[derive(Clone, serde::Serialize)] },
            quote! { #[derive(Clone, ::djogi::__private::serde::Serialize)] },
            quote! { #[cfg_attr(test, derive(Serialize))] },
        ] {
            // Skipping the encrypted fields does not make a derive of
            // unknown identity acceptable.
            let rejected = errors(encrypted(derive.clone(), quote! { #[serde(skip)] }));
            assert_eq!(
                rejected.len(),
                1,
                "one per derive path: {derive}: {rejected:?}"
            );
            assert!(
                rejected[0].contains("its `Serialize` impl comes from `#[model(serialize)]`"),
                "{derive}: {rejected:?}"
            );
        }
    }

    #[test]
    fn an_encrypted_model_without_a_serialize_flag_refuses_every_serialize_impl() {
        let out = expand(encrypted(quote! { #[derive(Clone)] }, quote! {}));
        assert!(!out.contains("compile_error"), "{out}");
        assert!(out.contains(PROBE), "the compile-time exclusion: {out}");
        assert!(
            out.contains("use::djogi::__private::serialize_probe::Fallbackas_;"),
            "{out}"
        );
        assert!(
            out.contains("implements`Serialize`,whichcouldserializethedecryptedvalues"),
            "{out}"
        );
        // Plain models are not checked.
        let plain = expand(quote! {
            #[derive(Clone, Serialize)]
            pub struct Vault { pub label: String }
        });
        assert!(!plain.contains(PROBE), "{plain}");
        assert!(!plain.contains("compile_error"), "{plain}");
    }

    #[test]
    fn model_serialize_derives_serialize_and_skips_every_encrypted_field() {
        let out = expand_with(
            quote! { table = "vaults", no_default, serialize },
            quote! {
                #[derive(Clone, Deserialize)]
                #[serde(rename_all = "camelCase")]
                pub struct Vault {
                    // An ordinary field the adopter skips keeps its skip.
                    #[serde(skip)]
                    pub scratch: String,
                    pub label: String,
                    #[field(protected(
                        sensitivity = "secret",
                        rationale = "encrypted",
                        codec = "aes256_gcm_v1"
                    ))]
                    pub token: Option<String>,
                    #[serde(rename = "r", skip_serializing)]
                    #[field(protected(
                        sensitivity = "secret",
                        rationale = "encrypted",
                        codec = "aes256_gcm_v1"
                    ))]
                    pub r#ref: String,
                }
            },
        );
        assert!(!out.contains("compile_error"), "{out}");
        assert!(
            out.contains(
                "#[derive(::djogi::__private::serde::Serialize)]\
                 #[serde(crate=\"::djogi::__private::serde\")]"
            ),
            "the derive, with Djogi's serde path, leads the attributes: {out}"
        );
        assert!(
            out.contains("#[serde(skip_serializing)]pubtoken:Option<String>"),
            "{out}"
        );
        assert!(
            out.contains("#[serde(rename=\"r\",skip_serializing)]pubr#ref:String"),
            "an existing skip is not repeated: {out}"
        );
        assert_eq!(
            out.matches("skip_serializing").count(),
            2,
            "exactly one skip per encrypted field: {out}"
        );
        assert!(!out.contains(PROBE), "{out}");
    }

    #[test]
    fn model_serialize_rejects_another_derive_and_conversions() {
        let rejected = errors_with(
            quote! { table = "vaults", no_default, serialize },
            quote! {
                #[derive(Clone, serde::Serialize)]
                #[serde(into = "VaultDto", crate = "serde")]
                #[cfg_attr(test, serde(remote = "Other"))]
                pub struct Vault { pub label: String }
            },
        );
        assert_eq!(rejected.len(), 4, "{rejected:?}");
        assert!(
            rejected[0].contains("remove `Serialize` from this derive"),
            "{rejected:?}"
        );
        assert!(
            rejected[1].contains("`#[serde(into = ...)]`"),
            "{rejected:?}"
        );
        assert!(
            rejected[2].contains("`#[serde(remote = ...)]`"),
            "{rejected:?}"
        );
        assert!(
            rejected[3].contains("`#[serde(crate = ...)]`"),
            "{rejected:?}"
        );
    }

    #[test]
    fn serialize_insecurely_lifts_the_exclusion_only_where_there_is_one() {
        let out = expand_with(
            quote! { table = "vaults", no_default, serialize_insecurely },
            encrypted(quote! { #[derive(Clone, Serialize)] }, quote! {}),
        );
        assert!(!out.contains("compile_error"), "{out}");
        assert!(!out.contains(PROBE), "{out}");
        let rejected = errors_with(
            quote! { table = "vaults", no_default, serialize_insecurely },
            quote! { pub struct Vault { pub label: String } },
        );
        assert_eq!(rejected.len(), 1, "{rejected:?}");
        assert!(
            rejected[0].contains("`Vault` stores none; remove it"),
            "{rejected:?}"
        );
        let both = errors_with(
            quote! { table = "vaults", no_default, serialize, serialize_insecurely },
            quote! { pub struct Vault { pub label: String } },
        );
        assert_eq!(both.len(), 1, "{both:?}");
        assert!(both[0].contains("cannot both be declared"), "{both:?}");
    }
}
