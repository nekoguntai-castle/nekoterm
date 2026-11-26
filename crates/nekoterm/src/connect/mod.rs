//! Bookmark -> SSH connection: option mapping, saved secrets, prompter wrapper.

pub mod mapping;
pub mod prompter;
pub mod test_conn;

pub use mapping::{
    ConfigHint, ConnectPlan, PlanDefaults, PlanError, config_hint, forward_failures,
    plan_from_bookmark, resolved_destination,
};
pub use prompter::{
    SavedSecrets, SavedSecretsPrompter, SharedCapture, TypedCapture, load_saved_secrets,
};
pub use test_conn::{TestReport, describe_failure, start_test};
pub mod flow;
