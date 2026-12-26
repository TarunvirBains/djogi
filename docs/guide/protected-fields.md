# Protected Fields (Data Governance)

Djogi provides first-class support for data governance through the `#[field(protected(...))]` attribute. This metadata allows you to declare the sensitivity, purpose, redaction policy, and encryption requirements for individual fields directly in your model.

## Overview

Data governance metadata serves several purposes in Djogi:
1. **Discovery:** Makes PII and sensitive data discoverable via `ModelDescriptor`.
2. **Audit Trail:** Requires a rationale for collecting sensitive data, aiding in GDPR and compliance audits.
3. **Redaction:** Declares that a value must not leave the model as stored. A visage can expose the field only through a presentation codec (see [Redaction Policies](#redaction-policies)).
4. **Encryption:** Triggers transparent [Encryption at Rest](./encrypted-at-rest.md) for secrets.
5. **Retention:** Labels data for downstream retention and deletion policies.

## Attribute Grammar

All governance metadata is nested under the `protected(...)` attribute. Top-level attributes like `#[field(sensitive = "...")]` are **not supported** and will be ignored or rejected by the parser.

### Complete Example

```rust
use djogi::prelude::*;

// No `Debug` derive: a model with an encrypted field (`recovery_code` below)
// gets a generated `Debug` that prints the field as `<redacted>`.
#[model(table = "users")]
#[derive(Clone)]
pub struct User {
    // PII field with sensitivity + redaction + retention
    #[field(
        expose(public),
        protected(
            sensitivity = "pii",
            rationale = "Email confirmation flow — GDPR Art. 6(1)(b)",
            redaction = "mask",
            retention = "extended",
            per_scope = {
                public = { presentation_codec = djogi::presentation::builtins::MaskString }
            }
        )
    )]
    pub email: String,

    // Explicit neutral sensitivity (no other keys allowed)
    #[field(protected(sensitivity = "none"))]
    pub status: Status,

    // Encrypted secret with archival retention
    #[field(protected(
        sensitivity = "secret",
        rationale = "Legacy recovery codes",
        codec = "aes256_gcm_v1",
        retention = "archival"
    ))]
    pub recovery_code: Option<String>,
}
```

### Supported Keys

| Key | Valid Values | Required? | Default | Notes |
|-----|-------------|-----------|---------|-------|
| `sensitivity` | `"none"`, `"internal"`, `"pii"`, `"sensitive"`, `"secret"` | **Yes** | - | `"none"` cannot be combined with any other keys. |
| `rationale` | any string | Yes* | - | Required when `sensitivity` is higher than `"none"`. |
| `redaction` | `"none"`, `"hash_id"`, `"mask"`, `"drop"` | No | `"none"` | `"hash_id"` is only valid on `HeerId`/`RanjId` fields. |
| `codec` | `"aes256_gcm_v1"` | No | `None` | Triggers encryption at rest. See [Encrypted at Rest](./encrypted-at-rest.md). |
| `retention` | `"transient"`, `"standard"`, `"extended"`, `"archival"` | No | `"standard"` | Used for data lifecycle management. |
| `per_scope` | `{ scope = { ... } }` | No | - | Declares [Presentation Codecs](./models.md#protected-fields-and-presentation-codecs) for visages. |

## Validation Rules

Djogi enforces several rules at compile time to ensure your governance metadata is coherent:

- **Sensitivity vs. Extra Keys:** If you set `sensitivity = "none"`, you cannot provide any other keys (rationale, redaction, codec, etc.). Either remove the `protected(...)` attribute entirely or raise the sensitivity level.
- **Mandatory Rationale:** Any field with sensitivity higher than `"none"` must provide a non-empty `rationale`. This ensures your codebase contains the "why" behind sensitive data collection.
- **Codec Registry:** The `codec` value must match a registered encryption codec (currently only `"aes256_gcm_v1"` is available).
- **Redacted exposure:** A field with `redaction = "mask"`, `"drop"` or `"hash_id"` needs a `per_scope` presentation codec for every scope that exposes it. See [Redaction Policies](#redaction-policies).
- **HashID Compatibility:** `redaction = "hash_id"` can only be used on fields whose type is `HeerId`, `RanjId`, or their variants. Using it on a `String` or `Integer` will trigger a compile-time error.

## Redaction Policies

A redaction policy says that the stored value must not leave the model
unnoticed. Djogi does not transform the value for you. It refuses to compile a
visage that would expose it as stored: every scope in `expose(...)` needs a
`per_scope` presentation codec.

| Policy | Meaning | Usual way to satisfy it |
|---|---|---|
| `"mask"` | Hide the content | `MaskString` or `MaskOptionString` |
| `"drop"` | Leave the field out | Do not expose it |
| `"hash_id"` | Show an opaque stand-in for an ID | Your own codec: the built-in HMAC codecs take strings |

`"none"` is the default and asks for nothing.

Use `Identity` to reveal the value to one scope on purpose. The visage's
`Debug` output still prints `<redacted>`.

A relation field with a policy cannot be embedded in a visage, and a visage
cannot embed the whole of a model that has a redacted field.

The policy covers visages only. The model's own `Debug` and `Serialize` and its
outbox events can still contain the value. A proxy must repeat its parent's
policy, or it does not compile.

A `#[derived(...)]` entry whose `sql` only names a redacted column does not
compile. An `sql` expression built from the column (`upper(email)`) and a `rust`
expression that reads it still compile and can contain the value.

## Presentation Codecs

For fine-grained control over how protected fields appear in different visages (e.g., masking emails in a "support" view but hashing them in a "public" view), use the `per_scope` key.

See the [Models Guide](./models.md#protected-fields-and-presentation-codecs) for detailed examples of `per_scope` usage.
