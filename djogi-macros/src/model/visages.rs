//! Emit visage structs + conversion impls from `#[model]`.
//! For each `#[model]` struct, generate four visage structs:
//! `{Model}Public`, `{Model}SelfView`, `{Model}Admin`, `{Model}Export`.
//! Each struct carries (in source order):
//! 1. Framework columns (`id`, `created_at`, `updated_at`) — always
//!    included in every visage, regardless of user annotations.
//! 2. User fields annotated with `expose(scope)` (scalar) or
//!    `expose(scope -> Peer)` (relation — narrow visage or full peer
//!    embed; see below). The deprecated `expose(scope = "Peer")`
//!    string-literal form is still parsed for backward compat but
//!    lowers to the same `RelationExposure` shape.
//!    Each visage derives `Debug`, `Clone`, `serde::Serialize`,
//!    `serde::Deserialize` unconditionally. Conversion impls:
//! - **Scalar-only** visage (no relation-form entries): `impl From<&Model>`
//!   infallible straight-line construction.
//! - **Relation-nesting** visage (at least one `expose(scope -> Peer)`
//!   entry on a relation field): `TryFrom<&PrefetchedRow<Model>>`,
//!   `TryFrom<&JoinedRow<Model>>` and `TryFrom<&Model>`, all with
//!   `Error = VisageError` and one shared body. A fetched row carries the
//!   related rows; a bare model carries only keys.
//!   A NULL optional relation is `None` and needs no loading. A set relation
//!   that was not loaded is `VisageError::UnresolvedRelation`. A loaded
//!   relation with no visible row is `None` when optional and
//!   `VisageError::RelatedRowMissing` when required.
//!
//! ## `expose(scope -> Peer)` grammar
//! Selects one of two embed shapes based on the peer path's last segment:
//! - **Narrow visage** — last segment is a `{Model}{Scope}` shape
//!   (`DepartmentPublic`); peer constructed via fallible `TryFrom`.
//! - **Full peer model** — last segment matches the relation target's
//!   ident (`Department`); peer cloned out of the resolved relation,
//!   serde derives delegate to the target's own (de)serialise impls.
//!   Optional FKs emit `Option<PeerVisage>` honestly at the type level.
//!   Path routing: every type reference in emitted code goes through
//!   `::djogi::*` so users never depend on `serde` / `time` / `heeranjid`
//!   directly.

use crate::model::attrs::{ExposeSpec, FieldAttrs, ModelAttrs, PkStrategy, detect_relation};
use crate::model::derived::{DerivedAttr, FallibilityShape, detect_fallibility_shape};
use crate::model::protected::{PerScopeCodecEntry, ProtectedSpec, RedactionLit};
use crate::model::storage::StorageFields;
use crate::model::visage_ctx::{
    ScopeMembership, VisageEmitContext, classify_field_for_scope, is_full_peer_for,
};
use proc_macro2::TokenStream;
use quote::{format_ident, quote, quote_spanned};
use syn::{Ident, ItemStruct};

/// Every scope emits one generated visage struct, in this fixed order.
pub(crate) const SCOPES: &[(&str, &str)] = &[
    ("public", "Public"),
    ("self_view", "SelfView"),
    ("admin", "Admin"),
    ("export", "Export"),
];

pub fn expand(
    struct_item: &ItemStruct,
    model_attrs: &ModelAttrs,
    field_attrs: &[FieldAttrs],
    derived_attrs: &[DerivedAttr],
    storage: &StorageFields,
) -> TokenStream {
    let source_name = &struct_item.ident;

    let n_framework = model_attrs.framework_field_count();

    // GH #227 — expand-time scope-validation pass.
    // `ExposeSpec::parse_entries` accepts any identifier-shaped scope key
    // (the membership check is deferred to here because field-attribute
    // parsing happens before model-attribute parsing). Now that the full
    // `ModelAttrs` is available, walk every user field's parsed
    // `expose(...)` declarations and reject any scope key that is not in
    // `BUILTIN_SCOPES ∪ visage_scopes`. The diagnostic carries the
    // model's full visage-scope universe so the adopter sees both the
    // built-ins and the custom set in one error.
    if let Err(e) = validate_field_scope_membership(struct_item, model_attrs, field_attrs) {
        return e.to_compile_error();
    }

    if let Err(e) = validate_visage_names(struct_item, model_attrs) {
        return e.to_compile_error();
    }

    // Concrete iteration set — built-in scopes first (preserving the
    // canonical Public / SelfView / Admin / Export order downstream code
    // depends on), then custom scopes in declaration order. The visage
    // emitter treats both classes uniformly; the only externally visible
    // distinction is whether the generated struct ident comes from the
    // built-in `SCOPES` table or from `model_attrs.visage_scopes`.
    let all_scopes: Vec<(String, String)> = SCOPES
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .chain(model_attrs.visage_scopes.iter().cloned())
        .collect();

    let visages: Vec<TokenStream> = all_scopes
        .iter()
        .map(|(scope, suffix)| {
            let ctx = VisageEmitContext {
                source: source_name,
                visage_ident: crate::model::visage_ctx::resolve_visage_ident(
                    source_name,
                    scope.as_str(),
                    suffix.as_str(),
                    &model_attrs.visage_names,
                ),
                canonical_ident: format_ident!("{source_name}{suffix}"),
                scope: scope.as_str(),
                struct_item,
                field_attrs,
                model_attrs,
                n_framework,
                derived_attrs,
                storage,
            };
            emit_projection_for_scope(&ctx)
        })
        .collect();

    quote! {
        #(#visages)*
    }
}

/// Walk every user field's parsed `expose(...)` declarations and confirm
/// each declared scope key is either a built-in or appears in
/// `model_attrs.visage_scopes` — GH #227.
/// Field-attribute parsing (`ExposeSpec::parse_entries`) is intentionally
/// permissive because the model-level `visage_scopes(...)` block may
/// follow the field declarations in source order, and darling invokes
/// `FromMeta` before the macro has parsed the model attributes. The
/// emit-time check below catches every typo / missing-scope case the
/// parser deferred.
fn validate_field_scope_membership(
    struct_item: &ItemStruct,
    model_attrs: &ModelAttrs,
    field_attrs: &[FieldAttrs],
) -> syn::Result<()> {
    let n_framework = model_attrs.framework_field_count();
    let user_field_pairs: Vec<_> = struct_item
        .fields
        .iter()
        .skip(n_framework)
        .zip(field_attrs.iter())
        .collect();

    let custom_scope_keys: Vec<&str> = model_attrs
        .visage_scopes
        .iter()
        .map(|(k, _)| k.as_str())
        .collect();

    for (field, attrs) in &user_field_pairs {
        for scope_name in attrs.expose.scalar_scopes.iter() {
            if !ExposeSpec::is_builtin_scope(scope_name)
                && !custom_scope_keys.contains(&scope_name.as_str())
            {
                return Err(unknown_scope_error(field, scope_name, &custom_scope_keys));
            }
        }
        for scope_name in attrs.expose.relation_scopes.keys() {
            if !ExposeSpec::is_builtin_scope(scope_name)
                && !custom_scope_keys.contains(&scope_name.as_str())
            {
                return Err(unknown_scope_error(field, scope_name, &custom_scope_keys));
            }
        }

        if let Some(spec) = attrs.protected.as_ref() {
            // GH #227 — `per_scope` codecs are scalar-only.
            // Relation fields already project through `expose(scope ->
            // Peer)` and the visage emitter never routes embedded peers
            // through presentation codecs. Reject the entire `per_scope`
            // block up front so adopters get a direct, field-local
            // diagnostic instead of a silently ignored declaration.
            if !spec.per_scope.is_empty() && detect_relation(&field.ty).is_some() {
                let field_name = field
                    .ident
                    .as_ref()
                    .expect("named-field structs only")
                    .to_string();
                return Err(syn::Error::new(
                    spec.per_scope_span.unwrap_or(spec.list_span),
                    format!(
                        "field `{field_name}` is a relation field, so \
                         `protected(per_scope = {{ ... }})` is not allowed here. \
                         Presentation codecs are scalar-only and must be attached \
                         to fields exposed with `expose(scope)`, not \
                         `expose(scope -> Peer)` relation embeds.",
                    ),
                ));
            }

            for entry in &spec.per_scope {
                if !ExposeSpec::is_builtin_scope(&entry.scope)
                    && !custom_scope_keys.contains(&entry.scope.as_str())
                {
                    let custom_part = if custom_scope_keys.is_empty() {
                        "no custom scopes declared on this model".to_string()
                    } else {
                        format!(
                            "custom scopes on this model: {}",
                            custom_scope_keys.join(", "),
                        )
                    };
                    return Err(syn::Error::new(
                        entry.scope_span,
                        format!(
                            "scope `{}` referenced inside `protected(per_scope = {{ ... }})` \
                             is not a known visage scope. Built-in scopes: public, self_view, \
                             admin, export. {}. Declare additional scopes via \
                             `#[model(visage_scopes(name = Suffix))]` on the model.",
                            entry.scope, custom_part,
                        ),
                    ));
                }

                // GH #227 — every `per_scope` entry must
                // target a scope the field itself exposes. Without this
                // cross-check, a codec declaration for a non-exposed
                // scope compiles but is dead: the visage emitter never
                // consults it because the field is absent from that
                // scope's generated visage.
                if !attrs.expose.scalar_scopes.contains(&entry.scope) {
                    let field_name = field
                        .ident
                        .as_ref()
                        .expect("named-field structs only")
                        .to_string();
                    let mut scalar_scope_names: Vec<&str> = attrs
                        .expose
                        .scalar_scopes
                        .iter()
                        .map(|s| s.as_str())
                        .collect();
                    scalar_scope_names.sort_unstable();
                    let exposed_scopes = if attrs.expose.scalar_scopes.is_empty() {
                        "this field is not exposed in any scalar visage scope".to_string()
                    } else {
                        format!(
                            "scalar expose scopes on this field: {}",
                            scalar_scope_names.join(", "),
                        )
                    };
                    return Err(syn::Error::new(
                        entry.scope_span,
                        format!(
                            "scope `{}` referenced inside `protected(per_scope = {{ ... }})` \
                             is not exposed on field `{field_name}`. `per_scope` entries must \
                             match the field's scalar `#[field(expose(...))]` scopes; \
                             {exposed_scopes}. Add `expose({})` to this field or remove the \
                             codec entry for that scope.",
                            entry.scope, entry.scope,
                        ),
                    ));
                }
            }

            // A field encrypted at rest holds a decrypted value only in
            // memory; a visage must present it through an explicit
            // per-scope codec (`Identity` reveals it deliberately) rather
            // than copying the plaintext into a public, serializable field.
            if spec.codec.is_some() {
                let mut unpresented: Vec<&str> = attrs
                    .expose
                    .scalar_scopes
                    .iter()
                    .filter(|scope| !spec.per_scope.iter().any(|e| e.scope == **scope))
                    .map(String::as_str)
                    .collect();
                unpresented.sort_unstable();
                if let Some(scope) = unpresented.first() {
                    let field_name = field
                        .ident
                        .as_ref()
                        .expect("named-field structs only")
                        .to_string();
                    return Err(syn::Error::new(
                        spec.codec_span.unwrap_or(spec.list_span),
                        format!(
                            "field `{field_name}` is encrypted at rest and exposed in visage \
                             scope `{scope}` without a presentation codec for that scope; a \
                             visage would carry its decrypted value into a public, \
                             serializable field. Present it explicitly: add \
                             `per_scope = {{ {scope} = {{ presentation_codec = Codec }} }}` \
                             to `protected(...)` — a masking codec such as `MaskString`, or \
                             `Identity` to reveal the plaintext deliberately — or remove \
                             `{scope}` from `expose(...)`.",
                        ),
                    ));
                }
            }

            validate_redacted_exposure(field, attrs, spec)?;
        }
    }

    Ok(())
}

/// Refuse to expose a field that declares a redaction policy unless the scope
/// names the codec that presents it. Djogi does not choose a transformation
/// itself, and a visage must not carry the stored value unnoticed.
fn validate_redacted_exposure(
    field: &syn::Field,
    attrs: &FieldAttrs,
    spec: &ProtectedSpec,
) -> syn::Result<()> {
    if spec.redaction == RedactionLit::None {
        return Ok(());
    }
    let field_name = field.ident.as_ref().expect("named-field structs only");
    let policy = spec.redaction.as_str();
    let span = spec.redaction_span.unwrap_or(spec.list_span);

    let mut embedded: Vec<&str> = attrs
        .expose
        .relation_scopes
        .keys()
        .map(String::as_str)
        .collect();
    embedded.sort_unstable();
    if let Some(scope) = embedded.first() {
        return Err(syn::Error::new(
            span,
            format!(
                "relation field `{field_name}` declares `redaction = \"{policy}\"` and is \
                 embedded in visage scope `{scope}`; an embedded peer cannot be redacted. \
                 Remove `{scope}` from `expose(...)`.",
            ),
        ));
    }

    let mut unpresented: Vec<&str> = attrs
        .expose
        .scalar_scopes
        .iter()
        .filter(|scope| !spec.per_scope.iter().any(|entry| entry.scope == **scope))
        .map(String::as_str)
        .collect();
    unpresented.sort_unstable();
    let Some(scope) = unpresented.first() else {
        return Ok(());
    };
    // `per_scope` is refused on a relation, so no codec can be suggested.
    if detect_relation(&field.ty).is_some() {
        return Err(syn::Error::new(
            span,
            format!(
                "relation field `{field_name}` declares `redaction = \"{policy}\"` and is \
                 exposed in visage scope `{scope}`; a relation cannot be presented through a \
                 codec. Remove `{scope}` from `expose(...)`.",
            ),
        ));
    }
    Err(syn::Error::new(
        span,
        format!(
            "field `{field_name}` declares `redaction = \"{policy}\"` and is exposed in visage \
             scope `{scope}` without a presentation codec for that scope; the visage would carry \
             the stored value. Remove `{scope}` from `expose(...)`, or present the field \
             explicitly: add `per_scope = {{ {scope} = {{ presentation_codec = Codec }} }}` to \
             `protected(...)`, with a codec that redacts the value, or `Identity` to reveal it \
             deliberately.",
        ),
    ))
}

fn unknown_scope_error(
    field: &syn::Field,
    scope_name: &str,
    custom_scope_keys: &[&str],
) -> syn::Error {
    let custom_part = if custom_scope_keys.is_empty() {
        "no custom scopes declared on this model".to_string()
    } else {
        format!(
            "custom scopes on this model: {}",
            custom_scope_keys.join(", "),
        )
    };
    syn::Error::new_spanned(
        field,
        format!(
            "unknown scope `{scope_name}` in `#[field(expose(...))]`. \
             Built-in scopes: public, self_view, admin, export. \
             {custom_part}. Declare additional scopes via \
             `#[model(visage_scopes(name = Suffix))]` on the model.",
        ),
    )
}

fn validate_visage_names(struct_item: &ItemStruct, model_attrs: &ModelAttrs) -> syn::Result<()> {
    let source = &struct_item.ident;
    let custom_scope_keys: Vec<&str> = model_attrs
        .visage_scopes
        .iter()
        .map(|(k, _)| k.as_str())
        .collect();

    let mut canonical_by_scope: Vec<(String, String)> = Vec::new();
    for (scope, suffix) in SCOPES {
        canonical_by_scope.push((scope.to_string(), format!("{source}{suffix}")));
    }
    for (scope, suffix) in &model_attrs.visage_scopes {
        canonical_by_scope.push((scope.clone(), format!("{source}{suffix}")));
    }

    let mut emitted_names: Vec<(String, String)> = Vec::new();
    for (scope, suffix) in SCOPES {
        let name = resolved_name(source, scope, suffix, &model_attrs.visage_names);
        emitted_names.push((scope.to_string(), name));
    }
    for (scope, suffix) in &model_attrs.visage_scopes {
        let name = resolved_name(source, scope, suffix, &model_attrs.visage_names);
        emitted_names.push((scope.clone(), name));
    }

    let model_keyed_suffixes = &[
        "Fields",
        "SqlFields",
        "Filter",
        "Related",
        "OuterRef",
        "Path",
        "Computed",
    ];
    let mut model_keyed_reserved: Vec<(Ident, &str)> = Vec::new();
    for suffix in model_keyed_suffixes {
        model_keyed_reserved.push((format_ident!("{source}{suffix}"), suffix));
    }

    for (scope_key, custom_ident) in &model_attrs.visage_names {
        let is_builtin = ExposeSpec::is_builtin_scope(scope_key);
        let is_custom = custom_scope_keys.contains(&scope_key.as_str());
        if !is_builtin && !is_custom {
            let custom_part = if custom_scope_keys.is_empty() {
                "no custom scopes declared on this model".to_string()
            } else {
                format!(
                    "custom scopes on this model: {}",
                    custom_scope_keys.join(", ")
                )
            };
            return Err(syn::Error::new(
                custom_ident.span(),
                format!(
                    "`visage_names(...)` names scope `{scope_key}`, which is not a \
                     scope on this model. Built-in scopes: public, self_view, admin, \
                     export. {custom_part}. Declare custom scopes via \
                     `#[model(visage_scopes(name = Suffix))]`.",
                ),
            ));
        }

        if custom_ident == source {
            return Err(syn::Error::new(
                custom_ident.span(),
                format!(
                    "`visage_names(...)` custom name `{custom_ident}` collides with the \
                     model type `{source}`. Pick a name distinct from the model.",
                ),
            ));
        }

        if let Some((reserved, suffix)) =
            model_keyed_reserved.iter().find(|(r, _)| custom_ident == r)
        {
            return Err(syn::Error::new(
                custom_ident.span(),
                format!(
                    "`visage_names(...)` custom name `{custom_ident}` collides with the \
                     `{reserved}` type the derive emits for model `{source}` (the \
                     `{suffix}` sibling). Pick a name that does not end in a reserved \
                     derive suffix (`Fields`, `SqlFields`, `Filter`, `Related`, \
                     `OuterRef`, `Path`, `Computed`) over the model name.",
                ),
            ));
        }

        let custom_name = custom_ident.to_string();
        if let Some((other_scope, _)) = canonical_by_scope
            .iter()
            .find(|(s, canon)| s != scope_key && *canon == custom_name)
        {
            return Err(syn::Error::new(
                custom_ident.span(),
                format!(
                    "`visage_names(...)` custom name `{custom_ident}` is the canonical \
                     name of scope `{other_scope}` on model `{source}`. The macro still \
                     emits `{custom_ident}` as the canonical alias for `{other_scope}`, \
                     so reusing it for scope `{scope_key}` would produce a duplicate \
                     definition. Use a name distinct from every scope's canonical \
                     `{{Model}}{{Scope}}` name.",
                ),
            ));
        }

        for (other_scope_key, other_emitted) in &emitted_names {
            if other_scope_key == scope_key {
                continue;
            }
            let other_fields = format_ident!("{other_emitted}Fields").to_string();
            let other_filter = format_ident!("{other_emitted}Filter").to_string();
            if custom_name == other_fields || custom_name == other_filter {
                return Err(syn::Error::new(
                    custom_ident.span(),
                    format!(
                        "`visage_names(...)` custom name `{custom_ident}` is the name of a \
                         sibling type (`{other_fields}` or `{other_filter}`) emitted for \
                         scope `{other_scope_key}` of model `{source}`. Pick a name that \
                         does not match any `{{Visage}}Fields` or `{{Visage}}Filter` type \
                         emitted for another scope.",
                    ),
                ));
            }
        }

        // Also guard against collisions with the canonical-alias siblings
        // emitted for OTHER renamed scopes. When scope T is renamed, the macro
        // emits `pub type {canonT}Fields = {CT}Fields;` (skipped for `pk =
        // None`) and `pub type {canonT}Filter = {CT}Filter;` as canonical
        // aliases keyed on the DEFAULT `{Model}{Scope}` name (see
        // `emit_projection_for_scope`). The sibling check above only covers
        // the CUSTOM-named siblings (`{CT}Fields` / `{CT}Filter`), so a custom
        // name equal to a canonical-alias sibling of another renamed scope —
        // e.g. scope `public` renamed to `UserSummary` emits `UserPublicFields`,
        // and a different scope named `UserPublicFields` — would otherwise fall
        // through to a bare E0428 with no span-precise guidance.
        for (other_scope_key, _other_ident) in &model_attrs.visage_names {
            if other_scope_key == scope_key {
                continue;
            }
            // The canonical alias is only emitted when the other scope is
            // actually renamed; `model_attrs.visage_names` membership is that
            // condition. Look up the other scope's DEFAULT `{Model}{Scope}`
            // name to form the canonical-alias sibling spellings.
            let Some((_, canon_of_other)) = canonical_by_scope
                .iter()
                .find(|(s, _)| s == other_scope_key)
            else {
                continue;
            };
            let other_canon_fields = format_ident!("{canon_of_other}Fields").to_string();
            let other_canon_filter = format_ident!("{canon_of_other}Filter").to_string();
            // The `{canonT}Fields` alias is suppressed for `pk = None` models
            // (those emit no `{Visage}Fields` struct), so only flag a Fields
            // collision when the alias is actually emitted.
            let emits_fields_alias = !matches!(model_attrs.pk, PkStrategy::None);
            if (emits_fields_alias && custom_name == other_canon_fields)
                || custom_name == other_canon_filter
            {
                return Err(syn::Error::new(
                    custom_ident.span(),
                    format!(
                        "`visage_names(...)` custom name `{custom_ident}` collides with a \
                         canonical-alias sibling (`{other_canon_fields}` or \
                         `{other_canon_filter}`) the macro emits for the renamed scope \
                         `{other_scope_key}` of model `{source}`. Pick a name that does not \
                         match any canonical-alias sibling type.",
                    ),
                ));
            }
        }
    }

    for i in 0..emitted_names.len() {
        for j in (i + 1)..emitted_names.len() {
            if emitted_names[i].1 == emitted_names[j].1 {
                let colliding = &emitted_names[i].1;
                let span_ident = model_attrs
                    .visage_names
                    .iter()
                    .find(|(k, _)| k == &emitted_names[i].0 || k == &emitted_names[j].0)
                    .map(|(_, ident)| ident.span())
                    .unwrap_or_else(|| source.span());
                return Err(syn::Error::new(
                    span_ident,
                    format!(
                        "two visages on `{source}` would be named `{colliding}` \
                         (scopes `{}` and `{}`). Each scope's visage must have a \
                         unique type name — adjust the `visage_names(...)` entry.",
                        emitted_names[i].0, emitted_names[j].0,
                    ),
                ));
            }
        }
    }

    Ok(())
}

fn resolved_name(
    source: &syn::Ident,
    scope: &str,
    suffix: &str,
    visage_names: &[(String, syn::Ident)],
) -> String {
    visage_names
        .iter()
        .find(|(k, _)| k == scope)
        .map(|(_, ident)| ident.to_string())
        .unwrap_or_else(|| format!("{source}{suffix}"))
}

/// Emit `::std::any::type_name::<CodecTy>()` for a codec type path.
/// Used in non-const runtime code paths (e.g. `VisageError`) where the
/// compiler can evaluate the fully resolved type identity at runtime.
fn codec_runtime_type_name_tokens(path: &syn::Path) -> TokenStream {
    quote! { ::std::any::type_name::<#path>() }
}

/// Emit a const-safe codec identity string for inventory submission.
/// GH #227: the old segment-join strategy lost fidelity
/// for single-segment imported paths (`MaskString`). The ideal fix is
/// `type_name::<CodecTy>()`, but this toolchain does not yet permit it
/// in the `inventory::submit!` static initializer. Use the next-best
/// const-safe identity:
/// - multi-segment paths keep their canonical `a::b::c` spelling;
/// - single-segment paths are prefixed with the model module's
///   `module_path!()` so the resulting string identifies the resolved
///   local binding unambiguously within the adopter crate.
fn codec_inventory_identity_tokens(path: &syn::Path) -> TokenStream {
    if path.segments.len() == 1 {
        quote! { ::std::concat!(::std::module_path!(), "::", ::std::stringify!(#path)) }
    } else {
        let joined = path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect::<Vec<_>>()
            .join("::");
        quote! { #joined }
    }
}

/// Look up the per-scope presentation codec entry (if any) for the
/// current scope on a field carrying `protected(per_scope = { ... })`.
/// Returns `Some` only when the field has a parsed `ProtectedSpec` whose
/// `per_scope` Vec contains an entry whose `scope` matches the emitter's
/// current scope. Otherwise returns `None`, signalling the scalar
/// fast-path (no codec dispatch).
fn lookup_per_scope_codec<'a>(
    attrs: &'a FieldAttrs,
    scope: &str,
) -> Option<&'a PerScopeCodecEntry> {
    attrs
        .protected
        .as_ref()
        .and_then(|spec| spec.per_scope.iter().find(|e| e.scope == scope))
}

fn emit_projection_for_scope(ctx: &VisageEmitContext<'_>) -> TokenStream {
    let source = ctx.source;
    let proj_name = &ctx.visage_ident;
    let scope = ctx.scope;
    let struct_item = ctx.struct_item;
    let field_attrs = ctx.field_attrs;
    let model_attrs = ctx.model_attrs;
    let n_framework = ctx.n_framework;
    let source_name_str = source.to_string();

    let fw_fields = framework_field_decls(model_attrs);
    let fw_inits = framework_field_inits(model_attrs);

    // #231 — pre-compute fallibility shape per scope-included
    // derived entry. The matched shape decides per-entry emission shape
    // (Shape1 propagates inner `?`; Shapes 2–5 add an outer `?`;
    // Infallible passes through unchanged). On parse failure of the
    // adopter's `rust` expression, fall through to a compile error
    // token stream so the diagnostic reaches the user crate.
    let mut derived_shapes: Vec<(usize, FallibilityShape)> = Vec::new();
    let scoped_derived: Vec<&DerivedAttr> = ctx.scope_derived().collect();
    for (i, d) in scoped_derived.iter().enumerate() {
        match detect_fallibility_shape(&d.rust, d.rust_span) {
            Ok(s) => derived_shapes.push((i, s)),
            Err(e) => return e.to_compile_error(),
        }
    }
    let any_fallible = derived_shapes.iter().any(|(_, s)| {
        matches!(
            s,
            FallibilityShape::Shape1TrailingQuestion | FallibilityShape::Shape2to5Result
        )
    });

    let mut user_fields: Vec<TokenStream> = Vec::new();
    let mut user_inits: Vec<TokenStream> = Vec::new();
    let mut has_relation_entry = false;
    // GH #227 — track whether ANY user field in this scope
    // routes through a `try_presentation_codec` codec. A fallible codec
    // anywhere flips the visage's conversion impl from
    // `From<&Source>` to `TryFrom<&Source, Error = VisageError>` so
    // `?` propagation reaches the boxed codec error.
    let mut has_try_codec = false;
    // GH #227 — accumulator for `inventory::submit!` blocks
    // emitted alongside the struct + impl. Each scalar field with a
    // per-scope codec contributes one submission; relation-form fields
    // skip this path entirely (codecs apply to leaf scalar columns,
    // not to embedded peer values).
    let mut codec_inventory_submissions: Vec<TokenStream> = Vec::new();
    // `Debug` entries in struct field order. A field encrypted at rest is
    // printed as a fixed marker: its presented value may be the plaintext
    // itself (`Identity`), and `Debug` output reaches logs.
    let mut debug_entries: Vec<TokenStream> = Vec::new();
    // Compile-time refusals of full-peer embeds over encrypted storage.
    let mut full_peer_checks: Vec<TokenStream> = Vec::new();
    let mut any_redacted = false;
    if !matches!(model_attrs.pk, PkStrategy::None) {
        debug_entries.push(quote! { .field("id", &self.id) });
    }
    debug_entries.push(quote! { .field("created_at", &self.created_at) });
    debug_entries.push(quote! { .field("updated_at", &self.updated_at) });

    let user_field_pairs: Vec<_> = struct_item
        .fields
        .iter()
        .skip(n_framework)
        .zip(field_attrs.iter())
        .collect();

    for (field, attrs) in user_field_pairs {
        let fname = field
            .ident
            .as_ref()
            .expect("named-field structs only — enforced in inject::expand");
        let fty = &field.ty;

        match classify_field_for_scope(field, attrs, scope) {
            ScopeMembership::Absent => continue,

            // Shape mismatch — emit a span-precise compile error. The
            // `msg` field carries a human-readable description of what
            // went wrong (scalar on relation or vice versa). We format
            // the scope into it at the call site because `classify_*`
            // does not have `scope` in context for the message string.
            ScopeMembership::Reject { .. } => {
                // Determine which direction the mismatch is, to give the
                // best error message.
                let msg = if detect_relation(fty).is_some() {
                    format!(
                        "relation fields require an explicit peer visage name; \
                         write `expose({scope} -> PeerProjection)`"
                    )
                } else {
                    format!(
                        "the `expose({scope} -> Peer)` form is only valid on \
                         relation fields (`ForeignKey<T>` / `OneToOneField<T>`)"
                    )
                };
                return syn::Error::new_spanned(field, msg).to_compile_error();
            }

            // Scalar form on scalar field — happy path. GH #227
            // splits this into two sub-paths:
            // - **No codec** (the existing case): field type and init
            // pass through unchanged.
            // - **Per-scope codec present**: the field type becomes the
            // codec's associated `Output` type, and the init dispatches
            // through `PresentationCodec::present` (infallible) or
            // `TryPresentationCodec::try_present` + `?` propagation
            // mapped to `VisageError::PresentationCodec` (fallible).
            // The dispatch routes through the trait so adopters can
            // define new codecs without changing the macro.
            ScopeMembership::Scalar => {
                let debug_name = crate::syn_util::column_name_from_ident(fname);
                if ctx.encrypted_field(fname).is_some() || attrs.is_redacted() {
                    any_redacted = true;
                    debug_entries.push(quote! {
                        .field(#debug_name, &::core::format_args!("<redacted>"))
                    });
                } else {
                    debug_entries.push(quote! { .field(#debug_name, &self.#fname) });
                }
                if let Some(entry) = lookup_per_scope_codec(attrs, scope) {
                    let codec_ty = &entry.codec_type;
                    let fname_str = fname.to_string();
                    let scope_str = scope.to_string();
                    let codec_type_name_for_err = codec_runtime_type_name_tokens(codec_ty);
                    let codec_type_name_for_inventory = codec_inventory_identity_tokens(codec_ty);

                    // Field type: route through `PresentationCodecInfo<Input>::Output`
                    // so any change to a codec's output type flows through to the
                    // visage struct without a separate annotation site.
                    user_fields.push(quote! {
                        pub #fname: <#codec_ty as ::djogi::presentation::PresentationCodecInfo<#fty>>::Output,
                    });

                    // Init: infallible vs fallible dispatch. The fallible
                    // arm maps the codec's error into a value-free
                    // `VisageError::PresentationCodec` through the
                    // library's mapper — a function value, so no
                    // generated closure consumes the error, which keeps a
                    // codec with an uninhabited error type free of
                    // unreachable-code warnings.
                    if entry.fallible {
                        has_try_codec = true;
                        user_inits.push(quote! {
                            #fname: <#codec_ty as ::djogi::presentation::TryPresentationCodec<#fty>>::try_present(&src.#fname)
                                .map_err(::djogi::VisageError::__presentation_codec(
                                    #source_name_str,
                                    #fname_str,
                                    #scope_str,
                                    #codec_type_name_for_err,
                                ))?,
                        });
                    } else {
                        user_inits.push(quote! {
                            #fname: <#codec_ty as ::djogi::presentation::PresentationCodec<#fty>>::present(&src.#fname),
                        });
                    }

                    // Inventory submission for this `(model, field, scope,
                    // codec)` usage. The `validate_startup` function
                    // pointer routes through the codec's trait const so
                    // adding new codecs requires zero changes to the
                    // submission shape.
                    let fallible_lit = entry.fallible;
                    codec_inventory_submissions.push(quote! {
                        ::djogi::__private::inventory::submit! {
                            ::djogi::presentation::inventory::PresentationCodecUsage::const_new(
                                #source_name_str,
                                #fname_str,
                                #scope_str,
                                #codec_type_name_for_inventory,
                                #fallible_lit,
                                || ::std::any::type_name::<#fty>(),
                                || ::std::any::type_name::<
                                    <#codec_ty as ::djogi::presentation::PresentationCodecInfo<#fty>>::Output
                                >(),
                                <#codec_ty as ::djogi::presentation::PresentationCodecInfo<#fty>>::validate_startup,
                            )
                        }
                    });
                } else {
                    user_fields.push(quote! { pub #fname: #fty, });
                    user_inits.push(quote! {
                        #fname: ::std::clone::Clone::clone(&src.#fname),
                    });
                }
            }

            // Relation form on relation field — optional relations emit
            // `pub field: Option<PeerVisage>`. The related row comes from the
            // conversion's source and goes through the peer's fallible
            // `TryFrom<&Target>` impl.
            // Full-peer vs narrow embed:
            // - If the user wrote `expose(scope -> Department)` and the
            // relation's target ident is `Department`, embed the full
            // peer model (clone the related row).
            // - Otherwise (path's last segment doesn't match the target
            // ident), treat as a narrow visage and route through
            // `<Peer as TryFrom<&Target>>::try_from(row)?`.
            ScopeMembership::RelationEmbed { exposure, nullable } => {
                has_relation_entry = true;
                let debug_name = crate::syn_util::column_name_from_ident(fname);
                debug_entries.push(quote! { .field(#debug_name, &self.#fname) });
                let relation_info = detect_relation(fty)
                    .expect("RelationEmbed implies detect_relation returned Some");
                let fname_str = fname.to_string();
                let peer_path = &exposure.peer;
                let is_full_peer = is_full_peer_for(exposure, &relation_info);

                let peer_init_expr = if is_full_peer {
                    // A full peer model is cloned decrypted into this
                    // serializable visage, so a peer storing an encrypted
                    // column is refused at compile time; a narrow peer
                    // visage presents its fields explicitly instead.
                    let msg = format!(
                        "visage field `{fname_str}` embeds the full `{}` model, which stores a \
                         column encrypted at rest; embedding it would copy the decrypted value \
                         into this visage. Embed one of `{}`'s visages instead (for \
                         example `expose({scope} -> {}Public)`), which presents encrypted \
                         fields explicitly",
                        relation_info.target_name,
                        relation_info.target_name,
                        relation_info.target_name,
                    );
                    // The same clone would carry a redacted column's stored
                    // value, past any codec the peer's own visages apply.
                    let redacted_msg = format!(
                        "visage field `{fname_str}` embeds the full `{0}` model, which declares a \
                         redaction policy; embedding it would copy the stored value into this \
                         visage. Embed one of `{0}`'s visages instead (for example \
                         `expose({scope} -> {0}Public)`), which presents redacted fields \
                         explicitly",
                        relation_info.target_name,
                    );
                    full_peer_checks.push(quote_spanned! {fname.span()=>
                        const _: () = {
                            if ::djogi::__private::storage_any_encrypted(
                                <#peer_path as ::djogi::__private::StorageModel>::STORAGE_COLUMNS,
                            ) {
                                ::core::panic!(#msg);
                            }
                            if !<#peer_path as ::djogi::__private::StorageModel>::REDACTED_COLUMNS
                                .is_empty()
                            {
                                ::core::panic!(#redacted_msg);
                            }
                        };
                    });
                    quote! { ::std::clone::Clone::clone(__djogi_peer) }
                } else {
                    // Narrow visage: dispatch via TryFrom<&Target>.
                    quote! {
                        <#peer_path as ::std::convert::TryFrom<&_>>::try_from(__djogi_peer)?
                    }
                };

                let target = &relation_info.target_type;
                let column = &debug_name;
                let refuse = |variant: &str| {
                    let variant = format_ident!("{variant}");
                    quote! {
                        return ::std::result::Result::Err(::djogi::VisageError::#variant {
                            model: #source_name_str,
                            field: #fname_str,
                            scope: #scope,
                        })
                    }
                };
                let not_loaded = refuse("UnresolvedRelation");
                let related = quote! {
                    ::djogi::__private::RelatedRows::related::<#target>(__djogi_rows, #column)
                };
                if nullable {
                    // A NULL key needs no loading. A set key that was not
                    // loaded is an error, because `None` would say there is no
                    // related row.
                    user_fields.push(quote! { pub #fname: ::std::option::Option<#peer_path>, });
                    user_inits.push(quote! {
                        #fname: match src.#fname {
                            ::std::option::Option::None => ::std::option::Option::None,
                            ::std::option::Option::Some(_) => match #related {
                                ::djogi::__private::RelatedRow::Loaded(__djogi_peer) => {
                                    ::std::option::Option::Some(#peer_init_expr)
                                }
                                ::djogi::__private::RelatedRow::Missing => ::std::option::Option::None,
                                ::djogi::__private::RelatedRow::NotLoaded => #not_loaded,
                            },
                        },
                    });
                } else {
                    let missing = refuse("RelatedRowMissing");
                    user_fields.push(quote! { pub #fname: #peer_path, });
                    user_inits.push(quote! {
                        #fname: match #related {
                            ::djogi::__private::RelatedRow::Loaded(__djogi_peer) => #peer_init_expr,
                            ::djogi::__private::RelatedRow::Missing => #missing,
                            ::djogi::__private::RelatedRow::NotLoaded => #not_loaded,
                        },
                    });
                }
            }
        }
    }

    // #231 — append derived-field decls and inits AFTER all
    // user column entries so the visage struct's field order is:
    // framework cols, user cols (in scope), derived entries.
    // The same order drives PROJECTION_LIST emission, FromPgRow
    // positional decode, and the From/TryFrom init body.
    let mut derived_field_decls: Vec<TokenStream> = Vec::new();
    let mut derived_field_inits: Vec<TokenStream> = Vec::new();
    for (i, d) in scoped_derived.iter().enumerate() {
        let name = &d.name;
        let ty = &d.ty;
        let doc = match &d.doc {
            Some(s) => quote! { #[doc = #s] },
            None => quote! {},
        };
        derived_field_decls.push(quote! {
            #doc
            pub #name: #ty,
        });
        let debug_name = crate::syn_util::column_name_from_ident(name);
        debug_entries.push(quote! { .field(#debug_name, &self.#name) });

        // Splice the adopter's `rust` expression. The `let model: &Source
        // = src;` rebind makes `model.<field>` syntax work without
        // retouching the existing emitter's `src` parameter binding.
        let rust_src = &d.rust;
        // The captured Rust expression is a single token stream — parse
        // once, splice once. Errors here surface as compile diagnostics
        // attached to the rust_span so the adopter sees the right
        // source-line anchor.
        let expr_tokens: TokenStream = match syn::parse_str::<syn::Expr>(rust_src) {
            Ok(e) => quote! { #e },
            Err(e) => {
                return syn::Error::new(
                    d.rust_span,
                    format!("`#[derived]` `rust` failed to parse as an expression: {e}"),
                )
                .to_compile_error();
            }
        };

        // Per-entry emission shape — see `DerivedAttr` fallibility
        // discussion in the spec's "From<&Model> / TryFrom<&Model>
        // emission" section.
        let shape = derived_shapes
            .get(i)
            .copied()
            .map(|(_, s)| s)
            .unwrap_or(FallibilityShape::Infallible);
        let init = match (any_fallible, shape) {
            // Whole visage is infallible — block returns T directly.
            (false, _) => quote! {
                #name: {
                    let model: &#source = src;
                    #expr_tokens
                },
            },
            // Visage is fallible, this entry is also fallible Shape 1
            // (trailing `?`). The inner `?` propagates from the splice
            // block to the surrounding try_from body; no outer `?`.
            (true, FallibilityShape::Shape1TrailingQuestion) => quote! {
                #name: {
                    let model: &#source = src;
                    #expr_tokens
                },
            },
            // Visage is fallible, this entry returns `Result<T, E>`
            // unwrap via outer `?`. The `?` desugars to
            // `Err(From::from(e))`, requiring `VisageError: From<E>`.
            (true, FallibilityShape::Shape2to5Result) => quote! {
                #name: {
                    let model: &#source = src;
                    #expr_tokens
                }?,
            },
            // Visage is fallible but this entry is infallible — block
            // returns T; no outer `?` (no Result to unwrap).
            (true, FallibilityShape::Infallible) => quote! {
                #name: {
                    let model: &#source = src;
                    #expr_tokens
                },
            },
        };
        derived_field_inits.push(init);
    }

    // Serde's derive macros emit paths into `::serde::*` internally; the
    // `#[serde(crate = "...")]` attribute redirects them so the emitted
    // code routes through `::djogi::__private::serde::*` and no direct
    // `serde` dependency is required in the user's crate.
    let derive_debug = if any_redacted {
        TokenStream::new()
    } else {
        quote! { ::std::fmt::Debug, }
    };
    let derive_path = quote! {
        #[derive(
            #derive_debug
            ::std::clone::Clone,
            ::djogi::__private::serde::Serialize,
            ::djogi::__private::serde::Deserialize,
        )]
        #[serde(crate = "::djogi::__private::serde")]
    };
    let proj_name_str = proj_name.to_string();
    let redacted_debug = if any_redacted {
        quote! {
            impl ::core::fmt::Debug for #proj_name {
                fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                    f.debug_struct(#proj_name_str)
                        #(#debug_entries)*
                        .finish()
                }
            }
        }
    } else {
        TokenStream::new()
    };

    // Dispatch on relation-nesting + derived-fallibility presence.
    // - **Scalar-only** visages with all-infallible derived entries
    // (or no derived entries at all) emit `impl From<&Source>`. The
    // stdlib provides a blanket `impl<T, U> TryFrom<U> for T where
    // U: Into<T>` (with `Error = Infallible`), so a scalar-only
    // visage automatically satisfies `TryFrom<&Source>` too.
    // Emitting an explicit `TryFrom<&Source, Error = VisageError>`
    // here would conflict with the stdlib blanket (E0119) — don't.
    // - **Relation-nesting** visages OR scalar-only visages with at
    // least one fallible derived entry emit
    // `impl TryFrom<&Source>` with `Error = VisageError`. Phase
    // #231 adds derived fallibility as a second trigger for
    // the TryFrom branch; the relation-nesting trigger is
    // unchanged. A scalar `From` is unsound when any of the
    // per-field init expressions may fail.
    // GH #227 — a fallible presentation codec is the third
    // trigger for the `TryFrom` branch alongside relation-nesting and
    // derived-fallibility. Any one of the three forces the visage's
    // conversion impl to surface `Result<Self, VisageError>` so `?`
    // propagation reaches the boxed codec error path.
    let needs_try_from = has_relation_entry || any_fallible || has_try_codec;
    let conv_impl = if has_relation_entry {
        // One body behind the three conversions, so they cannot differ. No
        // derived entry reaches it: `#[derived]` is refused in a scope that
        // nests a relation.
        quote! {
            const _: () = {
                fn __djogi_present<__DjogiRows: ::djogi::__private::RelatedRows>(
                    src: &#source,
                    __djogi_rows: &__DjogiRows,
                ) -> ::std::result::Result<#proj_name, ::djogi::VisageError> {
                    ::std::result::Result::Ok(#proj_name {
                        #(#fw_inits)*
                        #(#user_inits)*
                        #(#derived_field_inits)*
                    })
                }
                impl ::std::convert::TryFrom<&#source> for #proj_name {
                    type Error = ::djogi::VisageError;
                    fn try_from(src: &#source) -> ::std::result::Result<Self, Self::Error> {
                        __djogi_present(src, &::djogi::__private::NoRelatedRows)
                    }
                }
                impl ::std::convert::TryFrom<&::djogi::relation::PrefetchedRow<#source>>
                    for #proj_name
                {
                    type Error = ::djogi::VisageError;
                    fn try_from(
                        src: &::djogi::relation::PrefetchedRow<#source>,
                    ) -> ::std::result::Result<Self, Self::Error> {
                        __djogi_present(&src.row, src)
                    }
                }
                impl ::std::convert::TryFrom<&::djogi::relation::JoinedRow<#source>>
                    for #proj_name
                {
                    type Error = ::djogi::VisageError;
                    fn try_from(
                        src: &::djogi::relation::JoinedRow<#source>,
                    ) -> ::std::result::Result<Self, Self::Error> {
                        __djogi_present(&src.row, src)
                    }
                }
            };
        }
    } else if needs_try_from {
        quote! {
            impl ::std::convert::TryFrom<&#source> for #proj_name {
                type Error = ::djogi::VisageError;
                fn try_from(src: &#source) -> ::std::result::Result<Self, Self::Error> {
                    ::std::result::Result::Ok(Self {
                        #(#fw_inits)*
                        #(#user_inits)*
                        #(#derived_field_inits)*
                    })
                }
            }
        }
    } else {
        quote! {
            impl ::std::convert::From<&#source> for #proj_name {
                fn from(src: &#source) -> Self {
                    Self {
                        #(#fw_inits)*
                        #(#user_inits)*
                        #(#derived_field_inits)*
                    }
                }
            }
        }
    };

    // Emit the visage's sibling `Fields` + `Filter` types plus the
    // `DjogiVisageOf<Source>` seal. The emitter mirrors the same scope gate
    // used above so the accessor set on `{Visage}Fields` matches the field
    // set on the visage struct exactly.
    let fields_filter_seal = crate::model::visage_fields::expand(ctx);

    // Emit the visage's `::filter(...)` queryset entry block + the visage's
    // narrow `FromPgRow` impl. The emitter bails out for relation-embed
    // visages (the SELECT projection can't represent an embedded peer as a
    // single column) and for `pk = None` source models (no
    // `Model::table_name()` to reach).
    let queryset_entry = crate::model::visage_query::expand(ctx);

    // #231 — emit the `DjogiVisage` trait impl + the
    // `assert_derived_parity` inherent method, when applicable.
    let djogi_visage_impl = emit_djogi_visage_impl(ctx, &scoped_derived);
    let (parity_impl, visage_descriptor) = if scoped_derived.is_empty() {
        (TokenStream::new(), TokenStream::new())
    } else {
        (
            emit_assert_derived_parity(proj_name, &scoped_derived),
            emit_visage_descriptor(ctx, &scoped_derived),
        )
    };

    // When the adopter renamed this scope's visage, emit canonical-name
    // type aliases so existing relation embeddings, query entry points,
    // and downstream references that still name `{Model}{Scope}` keep
    // resolving. The aliases are zero-cost `type` items — transparent to
    // the relation-embedding emitter's textual peer-path resolution, which
    // runs at the *embedding* call site where the author wrote the
    // canonical name.
    let canonical_aliases = if ctx.canonical_ident != *proj_name {
        let canon = &ctx.canonical_ident;
        let canon_fields = format_ident!("{canon}Fields");
        let canon_filter = format_ident!("{canon}Filter");
        let proj_fields = format_ident!("{proj_name}Fields");
        let proj_filter = format_ident!("{proj_name}Filter");
        let alias_doc = format!(
            " Canonical-name alias for the [`{proj_name}`] visage. \
             `{canon}` is the default `{{Model}}{{Scope}}` name; this \
             model renamed the scope via `#[model(visage_names(...))]`. \
             The alias keeps relation embeddings (`expose(scope -> {canon})`) \
             and other references to the canonical name resolving without edits."
        );
        let fields_alias_doc = format!(
            " Canonical-name alias for [`{proj_fields}`]. Preserves the \
             `RootModel` generic so traversal through the canonical name \
             types identically to the custom name."
        );
        let filter_alias_doc = format!(
            " Canonical-name alias for [`{proj_filter}`]. Resolves the \
             positional `{{Model}}{{Scope}}Filter` name to the custom name's \
             filter type for the same scope, so filter builders written \
             against `{canon}Filter` see the same type as `{proj_filter}`."
        );
        // The `Fields` alias is only emitted for models that actually own a
        // `{Visage}Fields` struct. `pk = None` models emit only the
        // `{Visage}Filter` ZST (visage_fields.rs:88-94), so aliasing
        // `{canon}Fields` for them would point at a non-existent type. The
        // alias also carries the same `<RootModel = Source>` generic the
        // real `{Visage}Fields` struct declares, or traversal typing through
        // the canonical name breaks.
        let fields_alias = if matches!(ctx.model_attrs.pk, PkStrategy::None) {
            TokenStream::new()
        } else {
            quote! {
                #[doc = #fields_alias_doc]
                pub type #canon_fields<RootModel = #source> = #proj_fields<RootModel>;
            }
        };
        quote! {
            #[doc = #alias_doc]
            pub type #canon = #proj_name;

            #fields_alias

            #[doc = #filter_alias_doc]
            pub type #canon_filter = #proj_filter;
        }
    } else {
        TokenStream::new()
    };

    quote! {
        #derive_path
        pub struct #proj_name {
            #(#fw_fields)*
            #(#user_fields)*
            #(#derived_field_decls)*
        }

        #redacted_debug

        #(#full_peer_checks)*

        #conv_impl

        #fields_filter_seal

        #queryset_entry

        #djogi_visage_impl

        #parity_impl

        #visage_descriptor

        #canonical_aliases

        // GH #227 — `inventory::submit!` per
        // `(model, field, scope, codec)` usage. Emitted AFTER the
        // struct + impl block so the `inventory::submit!` macro sits
        // at item scope (where it must live) rather than inside the
        // struct's brace group. Empty when this scope has no
        // per-scope codec entries.
        #(#codec_inventory_submissions)*
    }
}

/// Compute the visage's projection-entry list: `(name, is_derived_alias)` pairs.
/// The order matches the visage struct's field order — framework
/// columns first (`id`, `created_at`, `updated_at`), then user columns
/// in declaration order (filtered to those exposed in the scope), then
/// derived entries in attribute declaration order. The `is_derived`
/// flag carries the discriminant the SELECT renderer uses to wrap
/// derived entries with `(<sql>) AS <alias>`.
/// Relation-embed entries are intentionally excluded — the visage's
/// SELECT projection cannot represent an embedded peer as a flat
/// column. `emit_djogi_visage_impl` and `emit_projection_list_string`
/// both honour this gate via the `RelationEmbed` skip in the scope
/// classifier.
pub(crate) fn projection_entries(ctx: &VisageEmitContext<'_>) -> Vec<(String, bool, String)> {
    // (name-or-alias, is_derived, sql-fragment-or-column-name)
    let model_attrs = ctx.model_attrs;
    let struct_item = ctx.struct_item;
    let field_attrs = ctx.field_attrs;
    let n_framework = ctx.n_framework;
    let scope = ctx.scope;

    let mut out: Vec<(String, bool, String)> = Vec::new();
    if matches!(model_attrs.pk, PkStrategy::None) {
        return out;
    }

    // Framework columns — present only for model-backed flat projections.
    out.push(("id".to_string(), false, "id".to_string()));
    out.push(("created_at".to_string(), false, "created_at".to_string()));
    out.push(("updated_at".to_string(), false, "updated_at".to_string()));

    let user_field_pairs: Vec<_> = struct_item
        .fields
        .iter()
        .skip(n_framework)
        .zip(field_attrs.iter())
        .collect();

    let mut saw_relation_embed = false;
    for (field, attrs) in &user_field_pairs {
        let Some(fname) = field.ident.as_ref() else {
            continue;
        };
        match classify_field_for_scope(field, attrs, scope) {
            ScopeMembership::Absent | ScopeMembership::Reject { .. } => continue,
            ScopeMembership::Scalar => {
                let col = crate::syn_util::column_name_from_ident(fname);
                out.push((col.clone(), false, col));
            }
            ScopeMembership::RelationEmbed { .. } => {
                saw_relation_embed = true;
                break;
            }
        }
    }

    // Relation-embed visages do not get a flat projection — clear the
    // list so the consumer (DjogiVisage trait impl, projection-list
    // emitter) knows to bail. The visage struct + From/TryFrom
    // conversion still exist; only the SELECT path is unsupported.
    if saw_relation_embed {
        return Vec::new();
    }

    // Append derived entries in attribute declaration order. The third
    // tuple slot carries the verbatim adopter `sql` so the SELECT
    // renderer can wrap it with `(<sql>) AS <alias>`.
    for d in ctx.scope_derived() {
        let name = d.name.to_string();
        let name = name.strip_prefix("r#").unwrap_or(name.as_str()).to_string();
        out.push((name, true, d.sql.clone()));
    }

    out
}

/// Render the SELECT list for `entries`, as returned by
/// [`projection_entries`]. Column entries pass through verbatim; derived
/// entries render as `(<sql>) AS <alias>`, with a line break before the
/// closing parenthesis so that a `--` comment at the end of the SQL cannot
/// swallow it.
pub(crate) fn render_projection_list(entries: &[(String, bool, String)]) -> String {
    let mut projection_list = String::new();
    for (i, (name, is_derived, payload)) in entries.iter().enumerate() {
        if i > 0 {
            projection_list.push_str(", ");
        }
        if *is_derived {
            projection_list.push('(');
            projection_list.push_str(payload);
            projection_list.push_str("\n) AS ");
            projection_list.push_str(name);
        } else {
            projection_list.push_str(name);
        }
    }
    projection_list
}

/// Emit the per-visage `DjogiVisage` trait impl, when the projection
/// has a flat (non-relation-embed) shape. Relation-embed visages skip
/// the impl — their SELECT path is unsupported, so the trait constants
/// would carry stale data.
fn emit_djogi_visage_impl(
    ctx: &VisageEmitContext<'_>,
    _scoped_derived: &[&DerivedAttr],
) -> TokenStream {
    let entries = projection_entries(ctx);
    if entries.is_empty() {
        return TokenStream::new();
    }
    let proj_name = &ctx.visage_ident;
    let scope = ctx.scope;

    // `COLUMNS` — every ordinal position's name. Column entries: the
    // raw column name. Derived entries: the alias.
    let columns_lits: Vec<TokenStream> = entries
        .iter()
        .map(|(name, _, _)| {
            let n = name.as_str();
            quote! { #n }
        })
        .collect();

    // `PROJECTIONS` — sealed `ProjectionEntry` list. Column entries
    // lower to `Column("<name>")`; derived entries lower to
    // `Derived { alias, sql }`.
    let projection_entry_lits: Vec<TokenStream> = entries
        .iter()
        .map(|(name, is_derived, payload)| {
            let n = name.as_str();
            let p = payload.as_str();
            if *is_derived {
                quote! {
                    ::djogi::__private::ProjectionEntry::Derived {
                        alias: #n,
                        sql: #p,
                    }
                }
            } else {
                quote! { ::djogi::__private::ProjectionEntry::Column(#n) }
            }
        })
        .collect();

    let projection_list = render_projection_list(&entries);

    let source = ctx.source;
    quote! {
        // #231 reconciliation — emit `type Model = #source`
        // so generic `V: DjogiVisage` consumers reach the source model
        // (and the source table via `<V::Model as
        // ::djogi::prelude::Model>::table_name()`) without threading
        // the model in as a separate type parameter.
        // GPT seal blocker fix — emit `DjogiVisageSealed` alongside
        // the trait impl. The `DjogiVisageOf<Self::Model>` supertrait
        // is satisfied reflexively for any `M: Model` (via the
        // `impl<M: Model> DjogiVisageOf<M> for M` blanket on the
        // pairing seal), so it cannot close the world on
        // `DjogiVisage` by itself — a hand-rolled
        // `impl DjogiVisage for MyModel { type Model = Self; ... }`
        // would otherwise pass. The metadata-only `DjogiVisageSealed`
        // supertrait has no reflexive blanket and is satisfied only
        // by the impl below, so the closed-world gate now lives at
        // the language level (modulo the documented `__private`
        // convention boundary — same precedent as `VisageSealed`,
        // `apps_seal`, `pk_seal`, and `hooks::__seal::Sealed`).
        impl ::djogi::__private::DjogiVisageSealed for #proj_name {}

        impl ::djogi::DjogiVisage for #proj_name {
            type Model = #source;
            const SCOPE: &'static str = #scope;
            const COLUMNS: &'static [&'static str] = &[ #(#columns_lits),* ];
            const PROJECTIONS: &'static [::djogi::__private::ProjectionEntry] = &[
                #(#projection_entry_lits),*
            ];
            const PROJECTION_LIST: &'static str = #projection_list;
        }
    }
}

/// Emit the `assert_derived_parity` inherent method AND the parallel
/// `impl DerivedParity for {Visage}` trait impl on a visage. Both are
/// only emitted when the visage has at least one derived entry in its
/// scope.
/// Compares ONLY the derived fields between two pre-constructed
/// visages; framework columns and storage columns are intentionally
/// not compared (their round-trip lossy `DateTime` truncation would
/// false-positive on high-precision timestamps regardless of any
/// derived drift). Short-circuits at the first mismatch.
/// Emits a `where <Ty>: PartialEq` bound per distinct derived type so
/// rustc's E0277 diagnostic anchors at the impl block (E_DJG_VDF_016
/// per the spec) rather than at the inner `!=` token.
/// # Two surfaces, one body
/// - **Inherent method** — `visage.assert_derived_parity(&other)`
///   resolves via Rust's inherent-method-first method resolution. No
///   trait import required at the call site; this is the ergonomic
///   shape integration tests use.
/// - **Trait impl** — `impl ::djogi::testing::DerivedParity for V`
///   carries the same body. Reachable from generic code that bounds
///   `where V: DerivedParity` — required by the async
///   [`::djogi::testing::assert_derived_parity_fetched`] free helper
///   (#231 reconciliation: CTO-required async convenience).
///   Method resolution in Rust prefers inherent methods over trait
///   methods for unqualified calls (`v.foo()`); the trait method is
///   reachable through generic bounds. Both surfaces share the same
///   comparison body, so adopters never see different behaviour
///   depending on which surface they reach.
fn emit_assert_derived_parity(
    proj_name: &syn::Ident,
    scoped_derived: &[&DerivedAttr],
) -> TokenStream {
    let proj_str = proj_name.to_string();

    let comparisons: Vec<TokenStream> = scoped_derived
        .iter()
        .map(|d| {
            let name = &d.name;
            let name_str = name.to_string();
            let stripped = name_str
                .strip_prefix("r#")
                .unwrap_or(name_str.as_str())
                .to_string();
            quote! {
                if self.#name != other.#name {
                    return ::std::result::Result::Err(
                        ::djogi::testing::DerivedParityError::Drift {
                            visage: #proj_str,
                            field: #stripped,
                        }
                    );
                }
            }
        })
        .collect();

    // Deduplicate ty tokens for the `where`-bound list. Token-level
    // equality is sufficient — distinct spellings of the same type
    // produce distinct bounds; the dedupe keeps the impl block from
    // listing the same bound twice.
    let mut seen: Vec<String> = Vec::new();
    let mut where_bounds: Vec<TokenStream> = Vec::new();
    for d in scoped_derived {
        let ty = &d.ty;
        let key = quote! { #ty }.to_string();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        where_bounds.push(quote! { #ty: ::std::cmp::PartialEq });
    }
    let where_clause = if where_bounds.is_empty() {
        TokenStream::new()
    } else {
        quote! { where #(#where_bounds),* }
    };

    let doc = format!(
        " Compare derived fields between two `{proj_str}` instances and \
         return `Err(DerivedParityError::Drift {{ ... }})` on the first \
         mismatch. Framework columns (`id`, `created_at`, `updated_at`) \
         and storage columns are NEVER compared — only fields populated \
         from `#[derived(...)]` declarations whose `scopes = [...]` list \
         includes this visage's scope.\n\n\
         See `docs/spec/visage-derived-fields.md` (#231) for the \
         parity-helper design rationale (the per-visage emission is \
         the macro's answer to round-trip-lossy timestamp false \
         positives + the absence of an auto-derived `PartialEq` on \
         visages)."
    );

    // The seal-only supertrait impl carries no body; the constraint
    // ladder it satisfies lives entirely on `DerivedParitySealed`'s
    // own definition site. The trait impl below carries the same
    // `where` bounds as the inherent so the `<Ty>: PartialEq`
    // diagnostic anchors at one stable site (E_DJG_VDF_016).
    quote! {
        // #231 reconciliation — route the seal through
        // `::djogi::__private::DerivedParitySealed`.md` (macro paths route through
        // `::djogi::*` only; never through `::djogi::testing::*`
        // submodules). The `__private` re-export aliases the same
        // `djogi::testing::private::DerivedParitySealed` trait, so
        // the seal closure does not change — only the path the
        // macro emits.
        impl ::djogi::__private::DerivedParitySealed for #proj_name {}

        impl #proj_name #where_clause {
            #[doc = #doc]
            pub fn assert_derived_parity(
                &self,
                other: &Self,
            ) -> ::std::result::Result<(), ::djogi::testing::DerivedParityError> {
                #(#comparisons)*
                ::std::result::Result::Ok(())
            }
        }

        impl ::djogi::testing::DerivedParity for #proj_name #where_clause {
            fn assert_derived_parity(
                &self,
                other: &Self,
            ) -> ::std::result::Result<(), ::djogi::testing::DerivedParityError> {
                #(#comparisons)*
                ::std::result::Result::Ok(())
            }
        }
    }
}

/// Emit one `inventory::submit!(VisageDescriptor { ... })` block for the
/// `(Source, Scope)` pair when at least one derived entry is in scope
/// (#231).
/// Structurally separate from the [`ModelDescriptor`] inventory the
/// migration differ walks: registers against
/// [`::djogi::descriptor::VisageDescriptor`]'s own
/// `inventory::collect!` collection, which migration / snapshot /
/// `build.rs` paths never iterate. The boundary mirrors the storage-
/// vs-projection split the rest of the visage-derived-fields surface
/// establishes.
/// # Per-entry contents
/// - `name` — derived field name (the `name = ...` key).
/// - `ty_path` — token-string rendering of the entry's `ty = ...`,
///   captured via `quote! { #ty }.to_string()`. The exact text
///   includes token-level whitespace (`"Option < String >"`) — that
///   is the source spelling documentation generators want.
/// - `sql` — adopter's SQL expression, verbatim.
/// - `rust` — adopter's Rust expression source, verbatim.
/// - `doc` — `Some("...")` when the entry declared `doc = "..."`,
///   `None` otherwise. The macro emits `None` / `Some("...")`
///   literally inside the const literal so the slice is fully
///   `&'static`.
/// - `scopes` — every scope the entry was declared against, in
///   source order.
fn emit_visage_descriptor(
    ctx: &VisageEmitContext<'_>,
    scoped_derived: &[&DerivedAttr],
) -> TokenStream {
    // Bail early if this scope's visage is not flat-projected. Same
    // gate the `DjogiVisage` trait impl uses — a relation-embed
    // visage has no flat SELECT shape, so a per-`(Model, scope)`
    // descriptor of its derived entries would describe a projection
    // that does not exist.
    let entries = projection_entries(ctx);
    if entries.is_empty() {
        return TokenStream::new();
    }
    if matches!(ctx.model_attrs.pk, PkStrategy::None) {
        return TokenStream::new();
    }

    let source_str = ctx.source.to_string();
    let scope_str = ctx.scope;
    let visage_str = ctx.visage_ident.to_string();

    let derived_entry_lits: Vec<TokenStream> = scoped_derived
        .iter()
        .map(|d| {
            // The name on the wire / struct field side strips `r#`
            // raw-prefix; the descriptor consumer expects the same
            // shape `COLUMNS` / `PROJECTION_LIST` carry.
            let raw_name = d.name.to_string();
            let name_stripped = raw_name
                .strip_prefix("r#")
                .unwrap_or(raw_name.as_str())
                .to_string();
            // Render the `syn::Type` to a token-string. Token-level
            // whitespace (`Option < String >`) is acceptable — this
            // is documentation-consumer surface, not a re-parsed
            // form.
            let ty_path_str = {
                let ty = &d.ty;
                quote! { #ty }.to_string()
            };
            let sql_str = &d.sql;
            let rust_str = &d.rust;
            let doc_tokens = match &d.doc {
                Some(s) => quote! { ::std::option::Option::Some(#s) },
                None => quote! { ::std::option::Option::None },
            };
            let scope_lits: Vec<TokenStream> = d
                .scopes
                .iter()
                .map(|s| {
                    let k = s.key;
                    quote! { #k }
                })
                .collect();
            quote! {
                ::djogi::descriptor::DerivedProjection {
                    name:    #name_stripped,
                    ty_path: #ty_path_str,
                    sql:     #sql_str,
                    rust:    #rust_str,
                    doc:     #doc_tokens,
                    scopes:  &[ #(#scope_lits),* ],
                }
            }
        })
        .collect();

    quote! {
        ::djogi::__private::inventory::submit! {
            ::djogi::descriptor::VisageDescriptor {
                model_name:  #source_str,
                scope:       #scope_str,
                visage_name: #visage_str,
                derived:     &[ #(#derived_entry_lits),* ],
            }
        }
    }
}

fn framework_field_decls(model_attrs: &ModelAttrs) -> Vec<TokenStream> {
    let mut out = Vec::new();
    match &model_attrs.pk {
        PkStrategy::HeerId => {
            out.push(quote! { pub id: ::djogi::types::HeerId, });
        }
        PkStrategy::RanjId => {
            out.push(quote! { pub id: ::djogi::types::RanjId, });
        }
        PkStrategy::HeerIdDesc => {
            out.push(quote! { pub id: ::djogi::types::HeerIdDesc, });
        }
        PkStrategy::RanjIdDesc => {
            out.push(quote! { pub id: ::djogi::types::RanjIdDesc, });
        }
        PkStrategy::Serial => {
            out.push(quote! { pub id: i32, });
        }
        PkStrategy::None => {}
        PkStrategy::Custom(path) => {
            out.push(quote! { pub id: #path, });
        }
    }
    out.push(quote! { pub created_at: ::djogi::types::DateTime, });
    out.push(quote! { pub updated_at: ::djogi::types::DateTime, });
    out
}

fn framework_field_inits(model_attrs: &ModelAttrs) -> Vec<TokenStream> {
    let mut out = Vec::new();
    match &model_attrs.pk {
        PkStrategy::None => {}
        _ => {
            out.push(quote! { id: ::std::clone::Clone::clone(&src.id), });
        }
    }
    out.push(quote! { created_at: src.created_at, });
    out.push(quote! { updated_at: src.updated_at, });
    out
}

#[cfg(test)]
mod tests {
    use super::{codec_inventory_identity_tokens, codec_runtime_type_name_tokens};

    #[test]
    fn codec_runtime_type_name_tokens_use_runtime_type_identity() {
        let codec_path: syn::Path = syn::parse_str("MaskString").expect("parse path");
        let tokens = codec_runtime_type_name_tokens(&codec_path).to_string();
        assert!(
            tokens.contains("type_name :: < MaskString > ()"),
            "expected runtime type_name emission, got: {tokens}"
        );
    }

    #[test]
    fn codec_inventory_identity_tokens_prefix_single_segment_paths_with_module_path() {
        let codec_path: syn::Path = syn::parse_str("MaskString").expect("parse path");
        let tokens = codec_inventory_identity_tokens(&codec_path).to_string();
        assert!(
            tokens.contains("concat !"),
            "expected concat-based const identity, got: {tokens}"
        );
        assert!(
            tokens.contains("module_path ! ()"),
            "expected module_path prefix, got: {tokens}"
        );
    }

    #[test]
    fn codec_inventory_identity_tokens_preserve_multi_segment_paths() {
        let codec_path: syn::Path =
            syn::parse_str("djogi::presentation::builtins::MaskString").expect("parse path");
        let tokens = codec_inventory_identity_tokens(&codec_path).to_string();
        assert!(
            tokens.contains("\"djogi::presentation::builtins::MaskString\""),
            "expected canonical literal identity, got: {tokens}"
        );
    }
}
