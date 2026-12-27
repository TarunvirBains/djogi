// A `#[derived]` entry whose `sql` only names a column encrypted at rest
// would fetch the ciphertext into a serializable visage, and its `rust`
// expression the decrypted value, without the presentation codec that
// `expose(...)` requires. These direct reads of the column, in each form
// the check recognises, are refused.

use djogi::prelude::*;

#[model(table = "derived_reads_vaults")]
#[derive(Clone)]
#[derived(name = bare, ty = "Vec<u8>", scopes = [public], sql = "token", rust = "Vec::new()")]
#[derived(name = upper, ty = "Vec<u8>", scopes = [public], sql = "TOKEN", rust = "Vec::new()")]
#[derived(name = quoted, ty = "Vec<u8>", scopes = [public], sql = "\"token\"", rust = "Vec::new()")]
#[derived(name = qualified, ty = "Vec<u8>", scopes = [public], sql = "Derived_Reads_Vaults . token", rust = "Vec::new()")]
#[derived(name = schema_qualified, ty = "Vec<u8>", scopes = [public], sql = "public.derived_reads_vaults.token", rust = "Vec::new()")]
#[derived(name = parenthesized, ty = "Vec<u8>", scopes = [public], sql = "((token))", rust = "Vec::new()")]
#[derived(name = commented, ty = "Vec<u8>", scopes = [public], sql = "/* the /* raw */ value */ token", rust = "Vec::new()")]
#[derived(name = converted, ty = "String", scopes = [public], sql = "token::text", rust = "String::new()")]
#[derived(name = cast_call, ty = "String", scopes = [public], sql = "CAST(token AS character varying(80)) COLLATE \"C\"", rust = "String::new()")]
#[derived(name = type_call, ty = "String", scopes = [public], sql = "text(token)", rust = "String::new()")]
#[derived(name = row_member, ty = "Vec<u8>", scopes = [public], sql = "(derived_reads_vaults).token", rust = "Vec::new()")]
#[derived(name = row_function, ty = "Vec<u8>", scopes = [public], sql = "token(derived_reads_vaults)", rust = "Vec::new()")]
#[derived(name = whole_row, ty = "String", scopes = [public], sql = "derived_reads_vaults::text", rust = "String::new()")]
#[derived(name = subselect, ty = "Vec<u8>", scopes = [public], sql = "(SELECT token)", rust = "Vec::new()")]
#[derived(name = unicode_escaped, ty = "Vec<u8>", scopes = [public], sql = "U&\"\\0074oken\"", rust = "Vec::new()")]
pub struct Vault {
    pub label: String,
    #[field(protected(
        sensitivity = "secret",
        rationale = "encrypted token",
        codec = "aes256_gcm_v1"
    ))]
    pub token: String,
}

fn main() {}
