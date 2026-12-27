//! `#[derive(CacheSchema)]`: the schema of a document stored as JSON.

use proc_macro2::TokenStream;
use quote::quote;
use syn::DeriveInput;

pub fn expand(input: &DeriveInput) -> TokenStream {
    sassi_codegen::generate_json_schema_impl(
        input,
        quote!(::djogi::cache::CacheSchema),
        quote!(::djogi::__private::cache_column),
        "cache_schema",
    )
}
