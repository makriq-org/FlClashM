//! Pure profile codec: share-link encoding/decoding, MRS rule-sets, rule compilation,
//! and bounded YAML profile parsing/rendering.
//!
//! Direct port of Go `core/profilecodec/*` and `core/backend/compile/yaml.go`.

pub mod links;
pub mod mrs;
pub mod rules;
pub mod yaml;

pub use links::{decode_links, encode_links};
pub use mrs::{RuleBehavior, RuleFormat, dump_mrs, encode_mrs};
pub use rules::{MAX_RESOURCE_BYTES, RuleSetInfo, compile_rules, dump_rules, inspect_resource};
pub use yaml::{parse_profile_yaml, render_yaml_from_json};
