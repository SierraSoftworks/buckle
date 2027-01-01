//! The shared, presentational components.

pub mod actions;
pub mod approve;
pub mod attention;
pub mod avatar;
pub mod blueprint;
pub mod changes;
pub mod commit;
pub mod countdown;
pub mod diff;
pub mod drift;
pub mod environment;
pub mod error_block;
pub mod host_card;
pub mod icons;
pub mod json_tree;
pub mod link;
pub mod list;
pub mod meter;
pub mod modal;
pub mod need;
pub mod pause;
pub mod pipeline;
pub mod plan;
pub mod revision;
pub mod run_action;
pub mod run_report;
pub mod search;
pub mod segmented;
pub mod shell;
pub mod split_button;
pub mod stack_actions;
pub mod timeline;
pub mod toast;
pub mod ui;
pub mod unit_card;
pub mod unit_locks;

pub use actions::{
    ActionsButton, action_items, drift_item, target_items, use_actions, use_drift_check,
    use_target_actions,
};
pub use approve::use_host_approval;
pub use changes::Changes;
pub use commit::{Commit, CommitCard};
pub use countdown::Countdown;
pub use diff::{DiffView, secret_text};
pub use drift::DriftPanel;
pub use error_block::ErrorBlock;
pub use host_card::HostLink;
pub use json_tree::JsonTree;
pub use link::RouteLink;
pub use meter::{Meter, Segment};
pub use modal::Confirm;
pub use need::need;
pub use pause::{pause_item, suspended_pill, use_unit_pause};
pub use pipeline::{Pipeline, use_fleet};
pub use plan::PlanGroupView;
pub use revision::{RevisionLog, use_revision_actions};
pub use run_action::{RunAction, UnitActions, use_unit_rollout};
pub use run_report::RunReportView;
pub use segmented::Segmented;
pub use split_button::{MenuItem, SplitButton};
pub use stack_actions::{StackButton, use_stack_actions, use_stack_changes};
pub use toast::{ToastHost, use_toast};
pub use ui::{Button, Empty, ErrorState, Kind, Loading, PageHead, Panel, Pill, Refresh, TraceLink};
pub use unit_locks::UnitLocks;
