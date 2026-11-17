//! The branch between the interactive shell and the headless CLI.
//!
//! Only the pure decision is tested: opening `tui::run` needs a real terminal,
//! and the ratatui rendering itself stays covered by `tests/tui.rs` through
//! `TestBackend`.

use maxfetch::cli::should_launch_tui;

#[test]
fn a_bare_invocation_launches_the_shell() {
    assert!(should_launch_tui(false, false));
}

#[test]
fn a_subcommand_never_launches_the_shell() {
    assert!(!should_launch_tui(true, false));
}

#[test]
fn no_tui_suppresses_the_shell_for_a_bare_invocation() {
    assert!(!should_launch_tui(false, true));
}

#[test]
fn no_tui_with_a_subcommand_keeps_the_headless_path() {
    assert!(!should_launch_tui(true, true));
}
