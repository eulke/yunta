//! The adapter contract: each case states one behaviour every CLI adapter
//! must have, and runs against every subject. A subject that cannot express
//! a fact fails the case; nothing is skipped.
//!
//! The process cases need a process of their own to kill, interrupt or read
//! the stderr of, so only the real subjects run them.

mod acp_subject;
mod actions;
mod cases;
mod codex_subject;
mod process;
mod read_back;
mod retry;
mod said;
mod subject;
mod turns;
mod wire;

use acp_subject::AcpSubject;
use codex_subject::CodexSubject;
use subject::{ClaudeCodeSubject, MockSubject};

/// Expands every contract case as a test of one module: `<module>::<case>`.
/// A subject given process macros runs its process cases too.
macro_rules! adapter_contract {
    ($module:ident, $subject:expr $(, $process:ident)*) => {
        mod $module {
            use super::*;

            #[tokio::test]
            async fn failure_causes_follow_the_classifier_table() {
                cases::failure_causes_follow_the_classifier_table(&$subject).await
            }

            #[tokio::test]
            async fn same_run_tool_call_is_logged_under_one_name() {
                cases::same_run_tool_call_is_logged_under_one_name(&$subject).await
            }

            #[tokio::test]
            async fn profile_gives_the_same_mode_and_coverage() {
                cases::profile_gives_the_same_mode_and_coverage(&$subject).await
            }

            #[tokio::test]
            async fn no_legacy_rail_hooks_are_installed() {
                cases::no_legacy_rail_hooks_are_installed(&$subject).await
            }

            #[tokio::test]
            async fn tokens_are_counted_once_and_absent_stays_absent() {
                cases::tokens_are_counted_once_and_absent_stays_absent(&$subject).await
            }

            #[tokio::test]
            async fn session_reports_the_model_the_cli_reports() {
                cases::session_reports_the_model_the_cli_reports(&$subject).await
            }

            #[tokio::test]
            async fn skills_are_staged_and_taken_back() {
                cases::skills_are_staged_and_taken_back(&$subject).await
            }

            #[tokio::test]
            async fn tiered_capabilities_minimum_matches_capabilities() {
                cases::tiered_capabilities_minimum_matches_capabilities(&$subject).await
            }

            #[tokio::test]
            async fn an_unknown_stream_line_is_tolerated_and_named() {
                cases::an_unknown_stream_line_is_tolerated_and_named(&$subject).await
            }

            #[tokio::test]
            async fn a_line_before_the_session_opens_fails_it() {
                cases::a_line_before_the_session_opens_fails_it(&$subject).await
            }

            #[tokio::test]
            async fn a_crashed_session_ends_the_stream_with_no_terminal_event() {
                cases::a_crashed_session_ends_the_stream_with_no_terminal_event(&$subject).await
            }

            #[tokio::test]
            async fn a_session_never_opens_under_unreadable_settings() {
                cases::a_session_never_opens_under_unreadable_settings(&$subject).await
            }

            #[tokio::test]
            async fn an_unknown_adapter_setting_is_reported_by_probe() {
                cases::an_unknown_adapter_setting_is_reported_by_probe(&$subject).await
            }

            #[tokio::test]
            async fn a_session_takes_multiple_turns_in_order() {
                turns::a_session_takes_multiple_turns_in_order(&$subject).await
            }

            #[tokio::test]
            async fn probe_reports_the_stub_version() {
                cases::probe_reports_the_stub_version(&$subject).await
            }

            #[tokio::test]
            async fn capabilities_are_the_ones_the_cli_declares() {
                cases::capabilities_are_the_ones_the_cli_declares(&$subject).await
            }

            #[tokio::test]
            async fn a_tool_use_never_persists_the_command_it_ran() {
                cases::a_tool_use_never_persists_the_command_it_ran(&$subject).await
            }

            #[tokio::test]
            async fn a_tool_call_reads_as_the_same_action_under_every_cli() {
                actions::a_tool_call_reads_as_the_same_action_under_every_cli(&$subject).await
            }

            #[tokio::test]
            async fn the_prompt_never_reaches_argv() {
                cases::the_prompt_never_reaches_argv(&$subject).await
            }

            #[tokio::test]
            async fn what_a_session_says_arrives_whole_and_in_order_and_never_its_reasoning() {
                said::what_a_session_says_arrives_whole_and_in_order_and_never_its_reasoning(
                    &$subject,
                )
                .await
            }

            #[tokio::test]
            async fn a_retry_notice_ends_nothing() {
                retry::a_retry_notice_ends_nothing(&$subject).await
            }

            $( $process!($subject); )*
        }
    };
}

/// The cases that need a process of their own, for a subject that runs one.
macro_rules! process_cases {
    ($subject:expr) => {
        #[tokio::test]
        async fn a_named_agent_reaches_the_cli() {
            cases::a_named_agent_reaches_the_cli(&$subject).await
        }

        #[tokio::test]
        async fn kill_terminates_the_whole_process_tree_including_grandchildren() {
            process::kill_terminates_the_whole_process_tree_including_grandchildren(&$subject).await
        }

        #[tokio::test]
        async fn a_dead_sessions_stderr_tail_never_carries_a_value_from_its_env() {
            process::a_dead_sessions_stderr_tail_never_carries_a_value_from_its_env(&$subject).await
        }

        #[tokio::test]
        async fn the_clis_environment_carries_the_sessions_mark() {
            process::the_clis_environment_carries_the_sessions_mark(&$subject).await
        }

        #[tokio::test]
        async fn a_command_in_a_group_of_its_own_is_gone_after_kill() {
            process::a_command_in_a_group_of_its_own_is_gone_after_kill(&$subject).await
        }

        #[tokio::test]
        async fn a_command_in_a_group_of_its_own_is_gone_after_interrupt_and_kill() {
            process::a_command_in_a_group_of_its_own_is_gone_after_interrupt_and_kill(&$subject)
                .await
        }

        #[tokio::test]
        async fn an_orphaned_command_is_gone_after_kill() {
            process::an_orphaned_command_is_gone_after_kill(&$subject).await
        }

        #[tokio::test]
        async fn an_orphaned_command_is_gone_once_its_stream_ends() {
            process::an_orphaned_command_is_gone_once_its_stream_ends(&$subject).await
        }

        #[tokio::test]
        async fn an_interrupted_session_that_leaves_ends_its_grace_at_once() {
            process::an_interrupted_session_that_leaves_ends_its_grace_at_once(&$subject).await
        }
    };
}

/// CLI-flag and raw-stdin cases specific to one-shot flag-configured CLIs.
macro_rules! cli_flag_cases {
    ($subject:expr) => {
        #[tokio::test]
        async fn effort_reaches_the_cli_or_is_left_to_it() {
            cases::effort_reaches_the_cli_or_is_left_to_it(&$subject).await
        }

        #[tokio::test]
        async fn isolated_session_loads_no_user_config() {
            cases::isolated_session_loads_no_user_config(&$subject).await
        }

        #[tokio::test]
        async fn network_opens_only_under_workspace_write() {
            cases::network_opens_only_under_workspace_write(&$subject).await
        }

        #[tokio::test]
        async fn prompt_travels_by_stdin_never_argv() {
            process::prompt_travels_by_stdin_never_argv(&$subject).await
        }
    };
}

// The mock has no process to kill, so it runs no process case.
adapter_contract!(mock, MockSubject);
adapter_contract!(
    claude_code,
    ClaudeCodeSubject,
    process_cases,
    cli_flag_cases
);
adapter_contract!(codex, CodexSubject, process_cases);
adapter_contract!(acp, AcpSubject, process_cases);
