//! Canonical per-field storage records for `#[model]` expansion.
//!
//! # What
//!
//! [`StorageFields::build`] walks the post-injection struct exactly once and
//! produces one [`StorageField`] per field — framework columns first, then
//! user fields in declaration order, aligned one-to-one with the struct's
//! field list. Each record carries:
//!
//! - the original Rust identifier (raw `r#` prefix kept, for member access);
//! - the canonical SQL column name (raw prefix stripped);
//! - the ordered [`WrapperShape`] and the logical value type beneath it;
//! - the [`BindKind`] chosen for that value type;
//! - an explicit [`StorageClass`] — a field is plain only because it was
//!   classified plain, never because a lookup fell through.
//!
//! # Why one record
//!
//! The row decoders, the joined-row decoder, and every generated write path
//! (create, create-with-id, create-or-find, save, bulk create / upsert) must
//! agree on a field's SQL name, wrapper order, bind strategy and at-rest
//! codec. Deriving those facts independently at each emitter let them drift:
//! raw identifiers leaked into SQL column lists, and a positional metadata
//! lookup that missed degraded an encrypted field into a plain one. Building
//! the records once, with the alignment checked, makes every consumer read
//! the same facts.

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::ItemStruct;

use super::attrs::{FieldAttrs, ModelAttrs, PkStrategy};
use super::sql_bind::{
    BindKind, FieldCodecBinding, WrapperShape, create_param_tokens, decode_field_tokens,
    decode_field_tokens_owned_by, decode_joined_field_tokens, push_bind_tokens,
};

/// How a field's value is held in its column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageClass {
    /// The column stores the field's own value (widened for narrow integer
    /// types).
    Plain,
    /// The column stores the at-rest encoding produced by the field's codec.
    Encrypted(FieldCodecBinding),
}

/// The validated storage facts for one struct field.
#[derive(Debug, Clone)]
pub struct StorageField {
    /// The Rust identifier as declared (keeps a raw `r#` prefix) — used for
    /// member access in generated code.
    pub ident: syn::Ident,
    /// Canonical SQL column name — the identifier with any raw `r#` prefix
    /// removed. Every generated SQL fragment names the column through this.
    pub column: String,
    /// Ordered `Option` / `Tracked` layering of [`Self::ty`].
    pub shape: WrapperShape,
    /// Bind strategy for the logical value type under the wrappers.
    pub bind: BindKind,
    /// Explicit plain / encrypted classification.
    pub storage: StorageClass,
    /// Whether the field declares a redaction policy. Framework columns
    /// never do.
    pub redacted: bool,
}

impl StorageField {
    /// The at-rest codec binding, when the field is encrypted.
    pub fn codec(&self) -> Option<&FieldCodecBinding> {
        match &self.storage {
            StorageClass::Plain => None,
            StorageClass::Encrypted(binding) => Some(binding),
        }
    }

    /// Emit a `__acc.push_bind(...)` statement binding the value held at
    /// `place`. `owned` is `true` when `place` may be moved out of (a
    /// by-value row in the bulk paths).
    pub fn push_bind(&self, place: TokenStream, owned: bool) -> TokenStream {
        push_bind_tokens(&self.bind, self.shape, place, owned, self.codec())
    }

    /// Emit the `(pre_decl, slice_entry)` pair binding the value held at
    /// `place` into a create-path params slice at position `slot`.
    pub fn slice_param(&self, place: TokenStream, slot: usize) -> (TokenStream, TokenStream) {
        create_param_tokens(&self.bind, self.shape, place, slot, self.codec())
    }

    /// Emit the ordinal decode expression for this field at `col_idx`.
    pub fn decode_ordinal(&self, col_idx: usize) -> TokenStream {
        decode_field_tokens(&self.bind, self.shape, col_idx, &self.column, self.codec())
    }

    /// Emit the ordinal decode expression for this field at `col_idx` in a
    /// decoder outside the model's impl blocks (a visage's), authenticating
    /// an encrypted field under the storage owner of `owner` — the model
    /// type declaring the field.
    pub fn decode_ordinal_owned_by(&self, col_idx: usize, owner: &TokenStream) -> TokenStream {
        decode_field_tokens_owned_by(
            &self.bind,
            self.shape,
            col_idx,
            &self.column,
            self.codec(),
            owner,
        )
    }

    /// Emit the by-name decode expression for this field, reading the
    /// column named by `col_name_expr`.
    pub fn decode_joined(&self, col_name_expr: TokenStream) -> TokenStream {
        decode_joined_field_tokens(&self.bind, self.shape, col_name_expr, self.codec())
    }
}

/// Every field of one model, framework columns first.
#[derive(Debug, Clone)]
pub struct StorageFields {
    fields: Vec<StorageField>,
    framework_count: usize,
}

impl StorageFields {
    /// Build the records for `struct_item`, which must already carry the
    /// injected framework fields (`id` unless `pk = None`, `created_at`,
    /// `updated_at`). `field_attrs` holds the user fields' parsed attributes
    /// in declaration order.
    ///
    /// # Errors
    ///
    /// - A user field type outside the supported wrapper shapes (spanned on
    ///   the type).
    /// - An internal error when the struct's field list and `field_attrs` do
    ///   not align one-to-one — every later emitter depends on that
    ///   alignment, so a mismatch stops expansion instead of silently
    ///   treating a field as plain.
    pub fn build(
        struct_item: &ItemStruct,
        model_attrs: &ModelAttrs,
        field_attrs: &[FieldAttrs],
    ) -> syn::Result<Self> {
        let framework_count = match model_attrs.pk {
            PkStrategy::None => 2,
            _ => 3,
        };
        let fields: Vec<&syn::Field> = struct_item.fields.iter().collect();
        if fields.len() != framework_count + field_attrs.len() {
            return Err(syn::Error::new_spanned(
                &struct_item.ident,
                "djogi internal error: the model's field list and its parsed field \
                 attributes are misaligned; please report this",
            ));
        }
        let mut out = Vec::with_capacity(fields.len());
        let mut errors: Option<syn::Error> = None;
        for (idx, field) in fields.into_iter().enumerate() {
            let Some(ident) = field.ident.clone() else {
                return Err(syn::Error::new_spanned(
                    field,
                    "djogi internal error: `#[model]` fields must be named",
                ));
            };
            let column = crate::syn_util::column_name_from_ident(&ident);
            if idx < framework_count {
                out.push(StorageField {
                    ident,
                    column,
                    shape: WrapperShape::Bare,
                    bind: BindKind::Direct,
                    storage: StorageClass::Plain,
                    redacted: false,
                });
                continue;
            }
            let fa = &field_attrs[idx - framework_count];
            if fa.ident.as_ref() != Some(&ident) {
                return Err(syn::Error::new_spanned(
                    &ident,
                    "djogi internal error: a field's parsed attributes belong to a \
                     different field; please report this",
                ));
            }
            let (shape, value_ty) = match WrapperShape::classify(&field.ty) {
                Ok(classified) => classified,
                Err(err) => {
                    match &mut errors {
                        Some(all) => all.combine(err),
                        None => errors = Some(err),
                    }
                    continue;
                }
            };
            let storage = match FieldCodecBinding::for_field(fa, &ident) {
                Some(binding) => StorageClass::Encrypted(binding),
                None => StorageClass::Plain,
            };
            out.push(StorageField {
                ident,
                column,
                shape,
                bind: BindKind::for_value(&value_ty),
                storage,
                redacted: fa.is_redacted(),
            });
        }
        if let Some(errors) = errors {
            return Err(errors);
        }
        Ok(Self {
            fields: out,
            framework_count,
        })
    }

    /// Every field, framework columns first, aligned with the struct.
    pub fn all(&self) -> &[StorageField] {
        &self.fields
    }

    /// The user-declared fields, aligned with the parsed field attributes.
    pub fn user(&self) -> &[StorageField] {
        &self.fields[self.framework_count..]
    }

    /// The user field whose canonical column name is exactly `column`.
    pub fn user_column(&self, column: &str) -> Option<&StorageField> {
        self.user().iter().find(|field| field.column == column)
    }

    /// `true` when any field this model maps is encrypted at rest. Such a
    /// model's decoded rows hold plaintext of the encrypted columns, so it
    /// is not cacheable, formats those fields redacted and builds its outbox
    /// payload from its plain columns only.
    pub fn has_encrypted(&self) -> bool {
        self.fields.iter().any(|field| field.codec().is_some())
    }

    /// Emit `impl ::djogi::__private::StorageModel` for the model, plus — for
    /// a proxy — the compile-time checks that it maps its parent's storage
    /// exactly.
    ///
    /// The storage owner is the model's own type name, or for a proxy the
    /// parent's owner (resolved transitively through
    /// `<Parent as StorageModel>::STORAGE_OWNER`). Encrypted columns encode
    /// and decode under that owner, so a proxy reads its parent's
    /// ciphertext under the identity it was written with.
    ///
    /// A proxy's expansion fails to compile when its table differs from the
    /// parent's, when it declares a column the parent does not declare, when
    /// a shared column's at-rest codec differs (a proxy cannot read or write
    /// an encrypted column as plain bytes, nor encrypt a plain one), or when
    /// an encrypted column's nullability differs. Each diagnostic points at
    /// the proxy's field or `proxy_for` value.
    pub fn emit_storage_model(
        &self,
        struct_item: &ItemStruct,
        model_attrs: &ModelAttrs,
    ) -> TokenStream {
        let name = &struct_item.ident;
        let (impl_generics, ty_generics, where_clause) = struct_item.generics.split_for_impl();
        let table = model_attrs.table.as_str();
        let columns = self.fields.iter().map(|f| {
            let column = f.column.as_str();
            let codec = codec_tokens(f);
            let nullable = f.shape.is_nullable();
            quote! { ::djogi::__private::StorageColumn::new(#column, #codec, #nullable) }
        });
        let redacted_columns = self
            .fields
            .iter()
            .filter(|f| f.redacted)
            .map(|f| f.column.as_str());
        // The model's own type name, as its descriptor records it.
        let own = name.to_string();
        let owner = match &model_attrs.proxy_for {
            Some(parent) => quote! { <#parent as ::djogi::__private::StorageModel>::STORAGE_OWNER },
            None => quote! { #own },
        };
        // A proxy's table holds every column its storage owner declares,
        // including ones the proxy does not map; queries classify column
        // references against that full set. An owner's table also holds the
        // tsvector column `#[model(fts = ...)]` generates, a plain column
        // the model declares no field for.
        let table_columns = match (&model_attrs.proxy_for, &model_attrs.fts) {
            (Some(parent), _) => quote! {
                const TABLE_COLUMNS: &'static [::djogi::__private::StorageColumn] =
                    <#parent as ::djogi::__private::StorageModel>::TABLE_COLUMNS;
            },
            (None, Some(_)) => {
                let declared = self.fields.iter().map(|f| {
                    let column = f.column.as_str();
                    let codec = codec_tokens(f);
                    let nullable = f.shape.is_nullable();
                    quote! { ::djogi::__private::StorageColumn::new(#column, #codec, #nullable) }
                });
                // The generated column's name (see `FtsDescriptor::column`).
                quote! {
                    const TABLE_COLUMNS: &'static [::djogi::__private::StorageColumn] = &[
                        #(#declared,)*
                        ::djogi::__private::StorageColumn::new(
                            "search",
                            ::core::option::Option::None,
                            true
                        ),
                    ];
                }
            }
            (None, None) => TokenStream::new(),
        };
        // The cache classification `CacheEligible` follows from: eligible
        // for a model with a primary key that maps no encrypted field (the
        // condition under which `cacheable::expand` emits the Sassi impls).
        let cache_classification =
            if !matches!(model_attrs.pk, PkStrategy::None) && !self.has_encrypted() {
                quote! { ::djogi::__private::cache_classification::Eligible }
            } else {
                quote! { ::djogi::__private::cache_classification::Ineligible }
            };
        // The event classification `EventPayload`'s seal follows from:
        // publishing for a storage owner with a primary key that declares
        // `events` (the condition under which `events::expand` emits the
        // impl), silent for every other model — a proxy included, whose
        // owner's policy is `STORAGE_EVENTS` below.
        let event_classification = if model_attrs.events
            && model_attrs.proxy_for.is_none()
            && !matches!(model_attrs.pk, PkStrategy::None)
        {
            quote! { ::djogi::__private::event_classification::Publishes }
        } else {
            quote! { ::djogi::__private::event_classification::Silent }
        };
        // Event policy is the storage owner's: a proxy inherits it (it
        // cannot declare `events` itself).
        let events = match &model_attrs.proxy_for {
            Some(parent) => {
                quote! { <#parent as ::djogi::__private::StorageModel>::STORAGE_EVENTS }
            }
            None => {
                let events = model_attrs.events;
                quote! { #events }
            }
        };
        // A proxy's list continues with its parent's; an owner's is the
        // trait default.
        let redactions = model_attrs.proxy_for.as_ref().map(|parent| {
            quote! {
                const REDACTIONS: &'static ::djogi::__private::Redactions =
                    &::djogi::__private::Redactions::new(
                        Self::REDACTED_COLUMNS,
                        ::core::option::Option::Some(
                            <#parent as ::djogi::__private::StorageModel>::REDACTIONS,
                        ),
                    );
            }
        });
        let parity = match &model_attrs.proxy_for {
            Some(parent) => self.emit_proxy_parity(name, parent, table),
            None => TokenStream::new(),
        };
        quote! {
            impl #impl_generics ::djogi::__private::StorageModel for #name #ty_generics #where_clause {
                const TYPE_NAME: &'static str = #own;
                const STORAGE_OWNER: &'static str = #owner;
                const STORAGE_TABLE: &'static str = #table;
                const STORAGE_COLUMNS: &'static [::djogi::__private::StorageColumn] = &[
                    #(#columns,)*
                ];
                #table_columns
                const STORAGE_EVENTS: bool = #events;
                const REDACTED_COLUMNS: &'static [&'static str] = &[#(#redacted_columns),*];
                #redactions
                type CacheClassification = #cache_classification;
                type EventClassification = #event_classification;
            }
            #parity
        }
    }

    /// Compile-time parity checks between a proxy and its parent's
    /// `StorageModel` constants. Each check panics during constant
    /// evaluation with a message naming the proxy, the column and the
    /// parent; the panic is spanned on the proxy's field (or `proxy_for`
    /// value for the table check) so the error points at the declaration.
    fn emit_proxy_parity(
        &self,
        proxy: &syn::Ident,
        parent: &syn::Ident,
        table: &str,
    ) -> TokenStream {
        let table_msg = format!(
            "proxy model `{proxy}` declares table `{table}`, which is not the table of its \
             parent `{parent}`; a proxy shares its parent's table, so declare the parent's \
             table name"
        );
        let mut checks = vec![quote_spanned! {parent.span()=>
            if !::djogi::__private::storage_str_eq(
                <#parent as ::djogi::__private::StorageModel>::STORAGE_TABLE,
                #table,
            ) {
                ::core::panic!(#table_msg);
            }
        }];
        for f in self.user() {
            let column = f.column.as_str();
            let codec = codec_tokens(f);
            let nullable = f.shape.is_nullable();
            let missing_msg = format!(
                "proxy model `{proxy}` declares column `{column}`, which its parent `{parent}` \
                 does not declare; a proxy can only map columns of the table it shares"
            );
            let declared = match f.codec() {
                Some(binding) => format!("with at-rest codec `{}`", binding.codec_id),
                None => "without an at-rest codec".to_owned(),
            };
            let codec_msg = format!(
                "proxy model `{proxy}` declares column `{column}` {declared}, which does not \
                 match how its parent `{parent}` stores the column; a proxy must declare each \
                 shared column with the same at-rest codec as its parent, otherwise it could \
                 read or write the stored ciphertext as a plain value, or store ciphertext the \
                 parent reads as plaintext"
            );
            let nullability_msg = format!(
                "proxy model `{proxy}` declares encrypted column `{column}` as {}, but its parent \
                 `{parent}` declares it {}; an encrypted column must have the same nullability \
                 on a proxy as on its parent",
                if nullable { "nullable" } else { "non-nullable" },
                if nullable { "non-nullable" } else { "nullable" },
            );
            if !f.redacted {
                let redaction_msg = format!(
                    "proxy model `{proxy}` declares column `{column}` without a redaction \
                     policy, but its parent `{parent}` declares one; repeat `redaction` on the \
                     proxy's field. To reveal the value in one scope, use the `Identity` \
                     presentation codec there"
                );
                checks.push(quote_spanned! {f.ident.span()=>
                    if ::djogi::__private::storage_contains(
                        <#parent as ::djogi::__private::StorageModel>::REDACTED_COLUMNS,
                        #column,
                    ) {
                        ::core::panic!(#redaction_msg);
                    }
                });
            }
            checks.push(quote_spanned! {f.ident.span()=>
                match ::djogi::__private::storage_find_column(
                    <#parent as ::djogi::__private::StorageModel>::STORAGE_COLUMNS,
                    #column,
                ) {
                    ::core::option::Option::None => ::core::panic!(#missing_msg),
                    ::core::option::Option::Some(__djogi_parent_column) => {
                        if !::djogi::__private::storage_codec_eq(__djogi_parent_column.codec, #codec) {
                            ::core::panic!(#codec_msg);
                        }
                        if __djogi_parent_column.codec.is_some()
                            && __djogi_parent_column.nullable != #nullable
                        {
                            ::core::panic!(#nullability_msg);
                        }
                    }
                }
            });
        }
        quote! {
            const _: () = {
                #(#checks)*
            };
        }
    }
}

/// `Option<&'static str>` tokens for a field's at-rest codec identifier.
fn codec_tokens(field: &StorageField) -> TokenStream {
    match field.codec() {
        Some(binding) => {
            let id = binding.codec_id.as_str();
            quote! { ::core::option::Option::Some(#id) }
        }
        None => quote! { ::core::option::Option::None },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_with_item(
        attr: TokenStream,
        item: TokenStream,
    ) -> (syn::Result<StorageFields>, ItemStruct, ModelAttrs) {
        let model_attrs = ModelAttrs::parse(attr).expect("model attrs parse");
        let mut struct_item: ItemStruct = syn::parse2(item).expect("struct parses");
        let field_attrs: Vec<FieldAttrs> = struct_item
            .fields
            .iter()
            .map(FieldAttrs::parse)
            .collect::<syn::Result<_>>()
            .expect("field attrs parse");
        crate::model::inject::expand(&mut struct_item, &model_attrs).expect("inject");
        let fields = StorageFields::build(&struct_item, &model_attrs, &field_attrs);
        (fields, struct_item, model_attrs)
    }

    fn build(attr: TokenStream, item: TokenStream) -> syn::Result<StorageFields> {
        build_with_item(attr, item).0
    }

    fn compact(tokens: &TokenStream) -> String {
        tokens
            .to_string()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    #[test]
    fn an_ordinary_model_owns_its_storage() {
        let (fields, item, attrs) = build_with_item(
            quote! { table = "vaults" },
            quote! {
                pub struct Vault {
                    #[field(protected(
                        sensitivity = "secret",
                        rationale = "encrypted",
                        codec = "aes256_gcm_v1"
                    ))]
                    pub token: Option<String>,
                }
            },
        );
        let emitted = compact(&fields.expect("build").emit_storage_model(&item, &attrs));
        assert!(
            emitted.contains("constSTORAGE_OWNER:&'staticstr=\"Vault\";"),
            "{emitted}"
        );
        assert!(
            emitted.contains("constSTORAGE_TABLE:&'staticstr=\"vaults\";"),
            "{emitted}"
        );
        assert!(
            emitted.contains(
                "::djogi::__private::StorageColumn::new(\"token\",::core::option::Option::Some(\"aes256_gcm_v1\"),true)"
            ),
            "{emitted}"
        );
        assert!(
            emitted.contains(
                "::djogi::__private::StorageColumn::new(\"id\",::core::option::Option::None,false)"
            ),
            "{emitted}"
        );
        assert!(
            !emitted.contains("const_:()"),
            "no parity checks: {emitted}"
        );
        assert!(
            emitted.contains("constSTORAGE_EVENTS:bool=false;"),
            "{emitted}"
        );
    }

    /// Every model records its own type name — a proxy included, whose
    /// owner is its parent's.
    #[test]
    fn every_model_records_its_own_type_name() {
        for (attr, item, own) in [
            (
                quote! { table = "vehicles" },
                quote! { pub struct Vehicle { pub plate: String } },
                "Vehicle",
            ),
            (
                quote! { table = "vehicles", proxy_for = Base },
                quote! { pub struct Truck { pub plate: String } },
                "Truck",
            ),
        ] {
            let (fields, item, attrs) = build_with_item(attr, item);
            let emitted = compact(&fields.expect("build").emit_storage_model(&item, &attrs));
            assert!(
                emitted.contains(&format!("constTYPE_NAME:&'staticstr=\"{own}\";")),
                "{emitted}"
            );
        }
    }

    #[test]
    fn an_owners_table_columns_include_its_generated_fts_column() {
        let (fields, item, attrs) = build_with_item(
            quote! { table = "books", fts(source = "title", dictionary = "english") },
            quote! { pub struct Book { pub title: String } },
        );
        let emitted = compact(&fields.expect("build").emit_storage_model(&item, &attrs));
        let table_columns = emitted
            .split("constTABLE_COLUMNS")
            .nth(1)
            .unwrap_or_else(|| panic!("an explicit TABLE_COLUMNS: {emitted}"));
        assert!(
            table_columns.contains(
                "::djogi::__private::StorageColumn::new(\"title\",::core::option::Option::None,false)"
            ),
            "{emitted}"
        );
        assert!(
            table_columns.contains(
                "::djogi::__private::StorageColumn::new(\"search\",::core::option::Option::None,true)"
            ),
            "{emitted}"
        );
        // The model's own columns stay its declared fields.
        let storage_columns = emitted
            .split("constSTORAGE_COLUMNS")
            .nth(1)
            .and_then(|rest| rest.split("constTABLE_COLUMNS").next())
            .expect("STORAGE_COLUMNS");
        assert!(!storage_columns.contains("\"search\""), "{emitted}");
    }

    #[test]
    fn event_policy_is_the_storage_owners() {
        let (fields, item, attrs) = build_with_item(
            quote! { table = "orders", events },
            quote! { pub struct Order { pub label: String } },
        );
        let emitted = compact(&fields.expect("build").emit_storage_model(&item, &attrs));
        assert!(
            emitted.contains("constSTORAGE_EVENTS:bool=true;"),
            "{emitted}"
        );
        let (fields, item, attrs) = build_with_item(
            quote! { table = "orders", proxy_for = Order },
            quote! { pub struct OrderView { pub label: String } },
        );
        let emitted = compact(&fields.expect("build").emit_storage_model(&item, &attrs));
        assert!(
            emitted.contains(
                "constSTORAGE_EVENTS:bool=<Orderas::djogi::__private::StorageModel>::STORAGE_EVENTS;"
            ),
            "a proxy inherits the owner's policy: {emitted}"
        );
    }

    #[test]
    fn a_redaction_policy_is_recorded_on_the_storage_model() {
        let (fields, item, attrs) = build_with_item(
            quote! { table = "contacts" },
            quote! {
                pub struct Contact {
                    #[field(protected(
                        sensitivity = "pii",
                        rationale = "contact address",
                        redaction = "mask"
                    ))]
                    pub email: String,
                    pub label: String,
                }
            },
        );
        let emitted = compact(&fields.expect("build").emit_storage_model(&item, &attrs));
        assert!(
            emitted.contains("constREDACTED_COLUMNS:&'static[&'staticstr]=&[\"email\"];"),
            "{emitted}"
        );
        let (fields, item, attrs) = build_with_item(
            quote! { table = "notes" },
            quote! { pub struct Note { pub label: String } },
        );
        let emitted = compact(&fields.expect("build").emit_storage_model(&item, &attrs));
        assert!(
            emitted.contains("constREDACTED_COLUMNS:&'static[&'staticstr]=&[];"),
            "{emitted}"
        );
    }

    #[test]
    fn a_proxy_inherits_its_owner_and_checks_parity() {
        let (fields, item, attrs) = build_with_item(
            quote! { table = "vaults", proxy_for = Vault },
            quote! {
                pub struct VaultView {
                    #[field(protected(
                        sensitivity = "secret",
                        rationale = "encrypted",
                        codec = "aes256_gcm_v1"
                    ))]
                    pub token: Option<String>,
                    pub label: String,
                }
            },
        );
        let emitted = compact(&fields.expect("build").emit_storage_model(&item, &attrs));
        assert!(
            emitted.contains(
                "constSTORAGE_OWNER:&'staticstr=<Vaultas::djogi::__private::StorageModel>::STORAGE_OWNER;"
            ),
            "{emitted}"
        );
        // One table check plus one check per user column; framework columns
        // exist on every model and are not re-checked.
        assert_eq!(
            emitted
                .matches("::djogi::__private::storage_find_column(")
                .count(),
            2,
            "{emitted}"
        );
        assert!(emitted.contains("storage_str_eq(<Vaultas"), "{emitted}");
        assert!(
            emitted.contains("declarescolumn`token`withat-restcodec`aes256_gcm_v1`"),
            "{emitted}"
        );
        assert!(
            emitted.contains("declarescolumn`label`withoutanat-restcodec"),
            "{emitted}"
        );
    }

    #[test]
    fn records_carry_canonical_columns_and_explicit_classification() {
        let fields = build(
            quote! { table = "records" },
            quote! {
                pub struct Records {
                    pub r#type: String,
                    #[field(protected(
                        sensitivity = "secret",
                        rationale = "encrypted",
                        codec = "aes256_gcm_v1"
                    ))]
                    pub r#ref: Tracked<Option<String>>,
                    pub level: Option<Tracked<u8>>,
                }
            },
        )
        .expect("records build");

        let columns: Vec<&str> = fields.all().iter().map(|f| f.column.as_str()).collect();
        assert_eq!(
            columns,
            ["id", "created_at", "updated_at", "type", "ref", "level"]
        );
        let user = fields.user();
        assert_eq!(user[0].ident.to_string(), "r#type");
        assert_eq!(user[0].storage, StorageClass::Plain);
        assert_eq!(user[1].shape, WrapperShape::TrackedNullable);
        let codec = user[1].codec().expect("encrypted field");
        assert_eq!(codec.field, "ref");
        assert_eq!(user[2].shape, WrapperShape::NullableTracked);
        assert_eq!(user[2].bind, BindKind::WidenToI16);
        assert_eq!(
            fields.user_column("ref").map(|f| f.ident.to_string()),
            Some("r#ref".to_string())
        );
        assert!(fields.user_column("r#ref").is_none());
        assert!(fields.user_column("created_at").is_none());
    }

    #[test]
    fn unsupported_wrapper_nesting_is_reported_for_every_field() {
        let err = build(
            quote! { table = "nested" },
            quote! {
                pub struct Nested {
                    pub a: Option<Option<String>>,
                    pub b: Tracked<Tracked<u8>>,
                }
            },
        )
        .expect_err("nested wrappers are rejected");
        let messages: Vec<String> = err.into_iter().map(|e| e.to_string()).collect();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(
            messages
                .iter()
                .all(|m| m.contains("unsupported `Option` / `Tracked` nesting")),
            "{messages:?}"
        );
    }
}
