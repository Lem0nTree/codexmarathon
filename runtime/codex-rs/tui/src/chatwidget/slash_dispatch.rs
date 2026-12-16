//! Slash-command dispatch and local-recall handoff for `ChatWidget`.
//!
//! `ChatComposer` parses slash input and stages recognized command text for local
//! Up-arrow recall before returning an input result. This module owns the app-level
//! dispatch step and records the staged entry once the command has been handled, so
//! slash-command recall follows the same submitted-input rule as ordinary text.

use super::*;
use crate::app::WindowsSandboxHost;
use crate::app_event::ManagedWorktreeMode;
use crate::app_event::MarathonLoginMode;
use crate::app_event::ThreadGoalSetMode;
use crate::bottom_pane::prompt_args::parse_slash_name;
use crate::bottom_pane::prompt_args::slash_args_elements;
use crate::bottom_pane::slash_commands::BuiltinCommandFlags;
use crate::bottom_pane::slash_commands::ServiceTierCommand;
use crate::bottom_pane::slash_commands::SlashCommandItem;
use crate::bottom_pane::slash_commands::find_slash_command;
use crate::goal_display::GOAL_USAGE;
use crate::goal_files::GoalDraft;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlashCommandDispatchSource {
    Live,
    Queued,
    QueuedPersistent,
}

struct PreparedSlashCommandArgs {
    args: String,
    text_elements: Vec<TextElement>,
    pending_pastes: Vec<(String, String)>,
    local_images: Vec<LocalImageAttachment>,
    remote_image_urls: Vec<String>,
    mention_bindings: Vec<MentionBinding>,
    source: SlashCommandDispatchSource,
}

const SIDE_STARTING_CONTEXT_LABEL: &str = "Side starting...";
const SIDE_SLASH_COMMAND_UNAVAILABLE_HINT: &str =
    "Press Ctrl+C to return to the main thread first.";
const GOAL_USAGE_HINT: &str = "Example: /goal improve benchmark coverage";
const RAW_USAGE: &str = "Usage: /raw [on|off]";
const USAGE_CHATGPT_LOGIN_REQUIRED: &str = "Sign in with ChatGPT to use /usage.";

impl ChatWidget {
    pub(crate) fn show_archive_confirmation(
        &mut self,
        side_thread_id: Option<ThreadId>,
        warning: String,
    ) {
        self.bottom_pane.show_selection_view(SelectionViewParams {
            title: Some("Archive this session?".to_string()),
            subtitle: Some(warning),
            footer_hint: Some(standard_popup_hint_line()),
            items: vec![
                SelectionItem {
                    name: "No, don't archive".to_string(),
                    description: Some("Return to the current session".to_string()),
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Yes, archive".to_string(),
                    description: Some("Archive this session now".to_string()),
                    actions: vec![Box::new(move |tx| {
                        tx.send(match side_thread_id {
                            Some(thread_id) => AppEvent::ArchiveSideThread(thread_id),
                            None => AppEvent::ArchiveCurrentThread,
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::confirmation()
        });
        self.request_redraw();
    }

    /// Dispatch a bare slash command and record its staged local-history entry.
    ///
    /// The composer stages history before returning `InputResult::Command`; this wrapper commits
    /// that staged entry after dispatch so slash-command recall follows the same "submitted input"
    /// rule as normal text.
    pub(super) fn handle_slash_command_dispatch(&mut self, cmd: SlashCommand) {
        self.dispatch_command(cmd);
        if cmd == SlashCommand::Goal && !self.persistent_mode_available() {
            self.bottom_pane.drain_pending_submission_state();
        }
        self.bottom_pane.record_pending_slash_command_history();
    }

    pub(super) fn handle_service_tier_command_dispatch(&mut self, command: ServiceTierCommand) {
        if self.active_side_conversation {
            self.add_error_message(format!(
                "'/{}' is unavailable in side conversations. {SIDE_SLASH_COMMAND_UNAVAILABLE_HINT}",
                command.name
            ));
            self.bottom_pane.drain_pending_submission_state();
            self.bottom_pane.record_pending_slash_command_history();
            return;
        }
        self.picker_usage_mut().record_command(&command.name);
        self.toggle_service_tier_from_ui(command);
        self.bottom_pane.record_pending_slash_command_history();
    }

    /// Dispatch an inline slash command and record its staged local-history entry.
    ///
    /// Inline command arguments may later be prepared through the normal submission pipeline, but
    /// local command recall still tracks the original command invocation. Treating this wrapper as
    /// the only input-result entry point avoids double-recording commands with inline args.
    pub(super) fn handle_slash_command_with_args_dispatch(
        &mut self,
        cmd: SlashCommand,
        args: String,
        text_elements: Vec<TextElement>,
    ) {
        self.dispatch_command_with_args(cmd, args, text_elements);
        self.bottom_pane.record_pending_slash_command_history();
    }

    /// Re-anchor the local daemon's sandbox at the session cwd. A profile ID
    /// cannot carry extra runtime roots or permissions from a remote executor.
    pub(super) fn local_workspace_permissions(
        &self,
    ) -> Option<&crate::legacy_core::config::Permissions> {
        if !self.remote_connection.as_ref()?.is_local_daemon {
            return None;
        }
        let matches_workspace = match &self.default_environment_cwd {
            // History and inferred sessions can borrow another thread's settings.
            Some(only) => {
                self.thread_settings_confirmed
                    && !self.read_only_history
                    && only.is_server_local
                    && only.cwd_is_only_root
                    && only.path.to_path_buf() == self.session_cwd().to_path_buf()
            }
            // Before thread creation, the TUI only has the startup workspace.
            None => {
                self.thread_id().is_none()
                    && self.session_workspace_roots() == std::slice::from_ref(self.session_cwd())
            }
        };
        // command/exec can reload a profile by ID, but cannot replay the
        // permission definitions that thread/start received from CLI flags.
        if !matches_workspace
            || self
                .config
                .config_layer_stack
                .layers_high_to_low()
                .any(|layer| {
                    matches!(layer.name, codex_config::ConfigLayerSource::SessionFlags)
                        && ["permissions", "sandbox_workspace_write", "network"]
                            .iter()
                            .any(|key| layer.config.get(*key).is_some())
                })
        {
            return None;
        }
        Some(&self.config.permissions)
    }

    pub(crate) fn diff_permission_profile(&self) -> Option<String> {
        self.local_workspace_permissions()?
            .active_permission_profile()
            .map(|profile| profile.id)
    }

    fn apply_plan_slash_command(&mut self) -> bool {
        if !self.collaboration_modes_enabled() {
            self.add_info_message(
                "Collaboration modes are disabled.".to_string(),
                Some("Enable collaboration modes to use /plan.".to_string()),
            );
            return false;
        }
        if let Some(mask) = collaboration_modes::plan_mask(self.model_catalog.as_ref()) {
            self.set_collaboration_mask_from_user_action(mask);
            true
        } else {
            self.add_info_message(
                "Plan mode unavailable right now.".to_string(),
                /*hint*/ None,
            );
            false
        }
    }

    fn request_side_conversation(
        &mut self,
        parent_thread_id: ThreadId,
        user_message: Option<UserMessage>,
    ) {
        self.set_side_conversation_context_label(Some(SIDE_STARTING_CONTEXT_LABEL.to_string()));
        self.request_redraw();
        self.app_event_tx.send(AppEvent::StartSide {
            parent_thread_id,
            mode: if user_message.is_some() {
                crate::app_event::SideStartMode::New
            } else {
                crate::app_event::SideStartMode::Reuse
            },
            user_message,
        });
    }

    pub(crate) fn sidebar_chooser_available(&self) -> bool {
        !self.review.is_review_mode && !self.is_external_writer_view()
    }

    fn request_empty_side_conversation(&mut self, cmd: SlashCommand) {
        let Some(parent_thread_id) = self.thread_id else {
            let command = cmd.command();
            self.add_error_message(format!(
                "'/{command}' is unavailable before the session starts."
            ));
            return;
        };

        self.request_side_conversation(parent_thread_id, /*user_message*/ None);
    }

    fn emit_raw_output_mode_changed(&self, enabled: bool) {
        self.app_event_tx
            .send(AppEvent::RawOutputModeChanged { enabled });
    }

    fn slash_command_blocked_by_active_task(
        &self,
        cmd: SlashCommand,
        source: SlashCommandDispatchSource,
    ) -> bool {
        if source == SlashCommandDispatchSource::Live && cmd.requires_dispatch_validation() {
            return self.is_user_turn_pending_or_running()
                || (cmd == SlashCommand::Review
                    && self.input_queue.has_queued_follow_up_messages());
        }

        (!cmd.available_during_task()
            && (self.turn_lifecycle.agent_turn_running
                || self.review.is_review_mode
                || (self.bottom_pane.is_task_running()
                    && (self.mcp_startup_status.is_none()
                        || self.input_queue.user_turn_pending_start))))
            || (matches!(cmd, SlashCommand::Resume | SlashCommand::Cd)
                && (self.input_queue.user_turn_pending_start
                    || self.turn_lifecycle.agent_turn_running))
            || (cmd == SlashCommand::Export && self.input_queue.suppress_queue_autosend)
    }

    pub(crate) fn dispatch_command(&mut self, cmd: SlashCommand) {
        self.dispatch_command_from_source(cmd, SlashCommandDispatchSource::Live);
    }

    fn dispatch_command_from_source(
        &mut self,
        cmd: SlashCommand,
        source: SlashCommandDispatchSource,
    ) {
        if cmd == SlashCommand::Pets && !self.pets_enabled() {
            return;
        }
        if !self.ensure_slash_command_allowed_in_side_conversation(cmd) {
            return;
        }
        if !self.ensure_side_command_allowed_outside_review(cmd) {
            return;
        }
        if self.slash_command_blocked_by_active_task(cmd, source) {
            let message = format!(
                "'/{}' is disabled while a task is in progress.",
                cmd.command()
            );
            self.add_to_history(history_cell::new_error_event(message));
            // Retain attachments when the composer has deferred consuming the draft.
            if self.bottom_pane.composer_text().is_empty() {
                self.bottom_pane.drain_pending_submission_state();
            }
            self.request_redraw();
            return;
        }

        // Bare /cd delegates to the inline argument dispatcher.
        if cmd != SlashCommand::Cd {
            self.picker_usage_mut().record_command(cmd.command());
        }
        if source == SlashCommandDispatchSource::Live && cmd.requires_dispatch_validation() {
            self.bottom_pane
                .set_composer_text(String::new(), Vec::new(), Vec::new());
            self.bottom_pane.drain_pending_submission_state();
        }

        match cmd {
            SlashCommand::Daybreak => {
                if !self.config.features.enabled(Feature::CliDaybreak) {
                    return;
                }
                let (model, _) = self.selected_model_and_effort();
                if self.model_requires_daybreak(&model) {
                    self.add_info_message(
                        format!("{model} requires Daybreak. Use /model to choose a model with Standard access."),
                        /*hint*/ None,
                    );
                    return;
                }
                if !self.daybreak_enabled {
                    if !self.daybreak_account_eligible() {
                        self.add_error_message("Daybreak requires the OpenAI provider with either ChatGPT sign-in or an API key with Daybreak support enabled.".into());
                        return;
                    }
                    if !crate::daybreak::available(self.model_catalog.models()) {
                        if crate::daybreak::availability(self.model_catalog.models()) == Some(false)
                        {
                            self.add_info_message(
                                "Daybreak is not available for this account. Apply at https://openai.com/form/enterprise-trusted-access-for-cyber/. Learn more at https://help.openai.com/en/articles/20001326.".into(),
                                /*hint*/ None,
                            );
                        } else {
                            self.add_error_message("Daybreak availability could not be determined from the connected host's model catalog.".into());
                        }
                        return;
                    }
                }
                let Some(thread_id) = self.thread_id else {
                    self.add_error_message(
                        "Daybreak is unavailable until the thread starts.".into(),
                    );
                    return;
                };
                self.app_event_tx.send(AppEvent::PersistDaybreakSelection {
                    thread_id,
                    enabled: !self.daybreak_enabled,
                });
            }
            SlashCommand::Feedback => {
                self.app_event_tx.send(AppEvent::OpenFeedback);
            }
            SlashCommand::New => {
                self.show_session_checkout_picker(ManagedWorktreeMode::New, /*name*/ None);
            }
            SlashCommand::Archive => {
                if self.active_side_conversation {
                    if let Some(target) = self.thread_id {
                        self.app_event_tx.send(AppEvent::RequestSideArchive(target));
                    }
                    return;
                }
                let warning = if self.bottom_pane.is_task_running() {
                    "This will stop the current turn and archive the session."
                } else {
                    "Are you sure? This will archive the current session"
                };
                self.show_archive_confirmation(/*side_thread_id*/ None, warning.to_string());
            }
            SlashCommand::Delete => {
                self.bottom_pane.show_selection_view(SelectionViewParams {
                    title: Some("Delete this session?".to_string()),
                    subtitle: Some(
                        "Also deletes subagents and saved side chats. Cannot be undone."
                            .to_string(),
                    ),
                    footer_hint: Some(standard_popup_hint_line()),
                    items: vec![
                        SelectionItem {
                            name: "No, keep this session".to_string(),
                            description: Some("Return to the current session".to_string()),
                            dismiss_on_select: true,
                            ..Default::default()
                        },
                        SelectionItem {
                            name: "Yes, delete and return to command center".to_string(),
                            description: Some("Permanently delete this session now".to_string()),
                            actions: vec![Box::new(|tx| {
                                tx.send(AppEvent::DeleteCurrentThread);
                            })],
                            dismiss_on_select: true,
                            ..Default::default()
                        },
                    ],
                    ..SelectionViewParams::confirmation()
                });
                self.request_redraw();
            }
            SlashCommand::Clear => {
                self.app_event_tx.send(AppEvent::ClearUi { name: None });
            }
            SlashCommand::Resume => {
                self.app_event_tx.send(AppEvent::OpenResumePicker);
            }
            SlashCommand::Fork => {
                self.show_session_checkout_picker(ManagedWorktreeMode::Fork, /*name*/ None);
            }
            SlashCommand::Worktree => {
                self.show_managed_worktree_picker();
            }
            SlashCommand::App => {
                let Some(thread_id) = self.thread_id else {
                    self.add_error_message(
                        "Session is still starting; try /app again in a moment.".to_string(),
                    );
                    return;
                };
                self.app_event_tx
                    .send(AppEvent::OpenDesktopThread { thread_id });
            }
            SlashCommand::Init => {
                const INIT_PROMPT: &str = include_str!("../../assets/prompt_for_init_command.md");
                self.submit_user_message(INIT_PROMPT.to_string().into());
            }
            SlashCommand::Compact => {
                if self.blocks_direct_input {
                    self.add_error_message(PARENT_OWNED_INPUT_MESSAGE.to_string());
                    return;
                }
                self.clear_token_usage();
                if !self.bottom_pane.is_task_running() {
                    self.bottom_pane.set_task_running(/*running*/ true);
                }
                self.bottom_pane.ensure_status_indicator();
                self.set_status(
                    compaction::COMPACTION_HEADER.to_string(),
                    Some(compaction::COMPACTION_DETAILS.to_string()),
                    StatusDetailsCapitalization::Preserve,
                    STATUS_DETAILS_DEFAULT_MAX_LINES,
                );
                self.input_queue.user_turn_pending_start = true;
                self.app_event_tx.compact();
            }
            SlashCommand::Recap => {
                let Some(thread_id) = self.thread_id else {
                    self.add_error_message(
                        "Session is still starting; try /recap again in a moment.".to_string(),
                    );
                    return;
                };
                self.app_event_tx
                    .send(AppEvent::GenerateRecap { thread_id });
            }
            SlashCommand::Review => {
                self.open_review_popup();
                if self.mcp_startup_status.is_some() {
                    self.defer_input_until_settings_applied();
                }
            }
            SlashCommand::Rename => {
                self.session_telemetry
                    .counter("codex.thread.rename", /*inc*/ 1, &[]);
                self.show_rename_prompt();
            }
            SlashCommand::Model => {
                self.open_model_popup();
                self.defer_input_until_settings_applied();
            }
            SlashCommand::Presets => {
                self.open_quick_dial_menu();
            }
            SlashCommand::Plan => {
                self.apply_plan_slash_command();
            }
            SlashCommand::Persistent => self.handle_persistent_command(cmd),
            SlashCommand::Goal
                if source != SlashCommandDispatchSource::Queued
                    && self.persistent_mode_available() =>
            {
                self.handle_persistent_command(cmd);
            }
            SlashCommand::Goal => {
                if !self.config.features.enabled(Feature::Goals) {
                    return;
                }
                if let Some(thread_id) = self.thread_id {
                    self.app_event_tx
                        .send(AppEvent::OpenThreadGoalMenu { thread_id });
                    self.append_message_history_entry("/goal".to_string());
                } else {
                    self.add_info_message(
                        GOAL_USAGE.to_string(),
                        Some(GOAL_USAGE_HINT.to_string()),
                    );
                }
            }
            SlashCommand::Voice => {
                self.app_event_tx.send(AppEvent::VoiceControl {
                    thread_id: self.thread_id(),
                    control: crate::app_event::VoiceControl::Toggle,
                });
            }
            SlashCommand::Side | SlashCommand::Btw => {
                self.request_empty_side_conversation(cmd);
            }
            SlashCommand::Dot => self
                .app_event_tx
                .send(AppEvent::Dot(crate::dot::Event::Open(None))),
            SlashCommand::Agents => {
                self.app_event_tx.send(AppEvent::OpenAgentsOverview);
            }
            SlashCommand::MultiAgents => {
                self.app_event_tx.send(AppEvent::OpenAgentPicker);
            }
            SlashCommand::Permissions => {
                // Hold queued prompts while the app checks whether it can open the menu.
                self.set_queue_autosend_suppressed(/*suppressed*/ true);
                self.permission_popup_pending = true;
                self.app_event_tx.send(AppEvent::OpenPermissionsPopup);
            }
            SlashCommand::Vim => {
                self.toggle_vim_mode_and_notify();
            }
            SlashCommand::Keymap => {
                self.open_keymap_picker();
            }
            SlashCommand::ElevateSandbox => {
                #[cfg(target_os = "windows")]
                {
                    if !self.builtin_command_flags().allow_elevate_sandbox {
                        // This command should not be visible/recognized outside degraded mode,
                        // but guard anyway in case something dispatches it directly.
                        return;
                    }

                    let Some(preset) = builtin_approval_presets()
                        .into_iter()
                        .find(|preset| preset.id == "auto")
                    else {
                        // Avoid panicking in interactive UI; treat this as a recoverable
                        // internal error.
                        self.add_error_message(
                            "Internal error: missing the 'auto' approval preset.".to_string(),
                        );
                        return;
                    };

                    if let Err(err) = self
                        .config
                        .permissions
                        .approval_policy
                        .can_set(&preset.approval)
                    {
                        self.add_error_message(err.to_string());
                        return;
                    }

                    self.session_telemetry.counter(
                        "codex.windows_sandbox.setup_elevated_sandbox_command",
                        /*inc*/ 1,
                        &[],
                    );
                    self.app_event_tx
                        .send(AppEvent::BeginWindowsSandboxElevatedSetup {
                            preset,
                            profile_selection: None,
                        });
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let _ = &self.session_telemetry;
                    // Not supported; on non-Windows this command should never be reachable.
                }
            }
            SlashCommand::Experimental => {
                self.open_experimental_popup();
            }
            SlashCommand::AutoReview => {
                self.open_auto_review_denials_popup();
            }
            SlashCommand::Memories => {
                self.open_memories_popup();
            }
            SlashCommand::Quit | SlashCommand::Exit => {
                self.request_quit_without_confirmation();
            }
            SlashCommand::Logout => {
                self.app_event_tx.send(AppEvent::Logout);
            }
            SlashCommand::Copy => {
                self.show_copy_picker();
            }
            SlashCommand::Export => {
                self.show_transcript_export_popup();
            }
            SlashCommand::Raw => {
                let enabled = self.toggle_raw_output_mode_and_notify();
                self.emit_raw_output_mode_changed(enabled);
            }
            SlashCommand::Tui => self.show_tui_mode_picker(),
            SlashCommand::Diff => {
                self.app_event_tx.send(AppEvent::OpenDiff {
                    thread_id: self.thread_id(),
                    cwd: self.session_cwd().clone(),
                });
            }
            SlashCommand::Mention => {
                self.insert_str("@");
            }
            SlashCommand::Skills => {
                self.open_skills_menu();
            }
            SlashCommand::Import => {
                self.app_event_tx
                    .send(AppEvent::OpenExternalAgentConfigMigration);
            }
            SlashCommand::Hooks => {
                self.add_hooks_output();
            }
            SlashCommand::Daemon => self.app_event_tx.send(AppEvent::OpenDaemonMenu),
            SlashCommand::Rc => self.app_event_tx.send(AppEvent::RemoteControl(
                crate::app::remote_control::Action::Menu,
            )),
            SlashCommand::Warnings => self.app_event_tx.send(AppEvent::OpenWarnings),
            SlashCommand::Status => {
                let quota_request = self.rate_limit_source().map(|_| uuid::Uuid::new_v4());
                self.show_status(quota_request);
                if let Some(request_id) = quota_request {
                    self.app_event_tx.send(AppEvent::RefreshRateLimits {
                        origin: RateLimitRefreshOrigin::StatusCommand { request_id },
                    });
                }
            }
            SlashCommand::Marathon => {
                self.show_marathon_help();
                self.request_marathon_status();
            }
            SlashCommand::Cd => {
                self.dispatch_command_with_args(SlashCommand::Cd, "~".to_string(), Vec::new());
            }
            SlashCommand::Pwd => {
                self.add_info_message(
                    format!(
                        "Current working directory: {}",
                        self.session_cwd().inferred_native_path_string()
                    ),
                    /*hint*/ None,
                );
            }
            SlashCommand::Usage => {
                if self.ensure_usage_command_available() {
                    self.open_usage_menu();
                }
            }
            SlashCommand::Ide => {
                self.handle_ide_command();
            }
            SlashCommand::DebugConfig => {
                self.add_debug_config_output();
            }
            SlashCommand::Title => {
                self.open_terminal_title_setup();
            }
            SlashCommand::Statusline => {
                self.open_status_line_setup();
            }
            SlashCommand::Config => {
                self.config_panel_reasoning_summary = None;
                self.open_config_panel();
                self.app_event_tx
                    .send(AppEvent::RefreshConfigReasoningSummary);
            }
            SlashCommand::Theme => {
                self.open_theme_picker();
            }
            SlashCommand::Pets => {
                self.open_pets_picker();
            }
            SlashCommand::Ps => {
                self.add_ps_output();
            }
            SlashCommand::Stop => {
                self.clean_background_terminals();
            }
            SlashCommand::MemoryDrop => {
                self.add_app_server_stub_message("Memory maintenance");
            }
            SlashCommand::MemoryUpdate => {
                self.add_app_server_stub_message("Memory maintenance");
            }
            SlashCommand::Mcp => {
                self.add_mcp_output(McpServerStatusDetail::ToolsAndAuthOnly);
            }
            SlashCommand::Apps => {
                self.add_connectors_output();
            }
            SlashCommand::Plugins => {
                if self.thread_params_mode == crate::ThreadParamsMode::Cloud
                    && self.config.features.enabled(Feature::Plugins)
                {
                    self.open_cloud_plugins_popup();
                    self.defer_input_until_settings_applied();
                    self.app_event_tx.send(AppEvent::RefreshPluginMentions);
                } else {
                    self.add_plugins_output();
                }
            }
            SlashCommand::Rollout => {
                if let Some(path) = self.rollout_path() {
                    self.add_info_message(
                        format!("Current rollout path: {}", path.display()),
                        /*hint*/ None,
                    );
                } else {
                    self.add_info_message(
                        "Rollout path is not available yet.".to_string(),
                        /*hint*/ None,
                    );
                }
            }
            SlashCommand::TestApproval => {
                use std::collections::HashMap;

                use crate::approval_events::ApplyPatchApprovalRequestEvent;
                use crate::diff_model::FileChange;

                self.on_apply_patch_approval_request(
                    "1".to_string(),
                    ApplyPatchApprovalRequestEvent {
                        call_id: "1".to_string(),
                        turn_id: "turn-1".to_string(),
                        changes: HashMap::from([
                            (
                                PathBuf::from("/tmp/test.txt"),
                                FileChange::Add {
                                    content: "test".to_string(),
                                },
                            ),
                            (
                                PathBuf::from("/tmp/test2.txt"),
                                FileChange::Update {
                                    unified_diff: "+test\n-test2".to_string(),
                                    move_path: None,
                                },
                            ),
                        ]),
                        reason: None,
                        grant_root: Some(PathBuf::from("/tmp")),
                    },
                );
            }
        }
    }

    /// Run an inline slash command.
    ///
    /// Branches that prepare arguments should pass `record_history: false` to the composer because
    /// the staged slash-command entry is the recall record; using the normal submission-history
    /// path as well would make a single command appear twice during Up-arrow navigation.
    pub(super) fn dispatch_command_with_args(
        &mut self,
        cmd: SlashCommand,
        args: String,
        text_elements: Vec<TextElement>,
    ) {
        if cmd == SlashCommand::Pets && !self.pets_enabled() {
            return;
        }
        if !self.ensure_slash_command_allowed_in_side_conversation(cmd) {
            return;
        }
        if !self.ensure_side_command_allowed_outside_review(cmd) {
            return;
        }
        if !cmd.supports_inline_args() {
            self.dispatch_command(cmd);
            return;
        }
        if self.slash_command_blocked_by_active_task(cmd, SlashCommandDispatchSource::Live) {
            let message = format!(
                "'/{}' is disabled while a task is in progress.",
                cmd.command()
            );
            self.add_to_history(history_cell::new_error_event(message));
            self.request_redraw();
            return;
        }

        let trimmed = args.trim();
        if trimmed.is_empty() {
            self.dispatch_command(cmd);
            return;
        }

        if cmd == SlashCommand::Goal {
            self.dispatch_prepared_command_with_args(
                cmd,
                PreparedSlashCommandArgs {
                    args,
                    text_elements,
                    pending_pastes: self.bottom_pane.composer_pending_pastes(),
                    local_images: self.bottom_pane.composer_local_images().to_vec(),
                    remote_image_urls: self.bottom_pane.remote_image_urls(),
                    mention_bindings: Vec::new(),
                    source: SlashCommandDispatchSource::Live,
                },
            );
            return;
        }

        let Some((prepared_args, prepared_elements)) =
            self.prepare_live_inline_args(args, text_elements)
        else {
            return;
        };
        self.dispatch_prepared_command_with_args(
            cmd,
            PreparedSlashCommandArgs {
                args: prepared_args,
                text_elements: prepared_elements,
                pending_pastes: Vec::new(),
                local_images: Vec::new(),
                remote_image_urls: Vec::new(),
                mention_bindings: Vec::new(),
                source: SlashCommandDispatchSource::Live,
            },
        );
    }

    fn prepare_live_inline_args(
        &mut self,
        args: String,
        text_elements: Vec<TextElement>,
    ) -> Option<(String, Vec<TextElement>)> {
        if self.bottom_pane.composer_text().is_empty() {
            Some((args, text_elements))
        } else {
            self.bottom_pane
                .prepare_inline_args_submission(/*record_history*/ false)
        }
    }

    fn clear_live_goal_submission(&mut self) {
        self.bottom_pane
            .set_composer_text(String::new(), Vec::new(), Vec::new());
        self.bottom_pane.set_composer_pending_pastes(Vec::new());
        self.bottom_pane.drain_pending_submission_state();
        if self.bottom_pane.composer_is_vim_enabled() {
            self.bottom_pane.enable_vim_in_insert_mode();
        }
    }

    fn prepared_inline_user_message(
        &mut self,
        args: String,
        text_elements: Vec<TextElement>,
        mut local_images: Vec<LocalImageAttachment>,
        mut remote_image_urls: Vec<String>,
        mut mention_bindings: Vec<MentionBinding>,
        source: SlashCommandDispatchSource,
    ) -> UserMessage {
        if source == SlashCommandDispatchSource::Live {
            local_images = self
                .bottom_pane
                .take_recent_submission_images_with_placeholders();
            remote_image_urls = self.take_remote_image_urls();
            mention_bindings = self.bottom_pane.take_recent_submission_mention_bindings();
        }
        UserMessage {
            text: args,
            local_images,
            remote_image_urls,
            text_elements,
            mention_bindings,
        }
    }

    fn dispatch_prepared_command_with_args(
        &mut self,
        cmd: SlashCommand,
        prepared: PreparedSlashCommandArgs,
    ) {
        let PreparedSlashCommandArgs {
            args,
            text_elements,
            pending_pastes,
            local_images,
            remote_image_urls,
            mention_bindings,
            source,
        } = prepared;
        let trimmed = args.trim();
        if trimmed.is_empty() {
            self.dispatch_command_from_source(cmd, source);
            return;
        }
        self.picker_usage_mut().record_command(cmd.command());
        match cmd {
            SlashCommand::Rc => self.add_error_message(
                "Open /rc and choose Disable to turn off remote control.".into(),
            ),
            SlashCommand::Model if !trimmed.is_empty() => {
                self.handle_model_command_args(trimmed);
                self.app_event_tx.send(AppEvent::SettingsSelectionClosed);
            }
            SlashCommand::Title => {
                self.handle_terminal_title_command_args(trimmed);
                self.app_event_tx.send(AppEvent::SettingsSelectionClosed);
            }
            SlashCommand::Statusline => {
                self.handle_status_line_command_args(trimmed);
                self.app_event_tx.send(AppEvent::SettingsSelectionClosed);
            }
            SlashCommand::Permissions
                if self.windows_sandbox_local_server
                    && self.windows_sandbox_host != WindowsSandboxHost::Remote
                    && self.windows_sandbox_config.requirements.is_none() =>
            {
                self.set_queue_autosend_suppressed(/*suppressed*/ true);
                self.app_event_tx.send(AppEvent::ResolvePermissionProfile {
                    profile_id: trimmed.to_string(),
                });
            }
            SlashCommand::Permissions => self.select_permission_profile(trimmed),
            SlashCommand::Export => {
                self.set_queue_autosend_suppressed(/*suppressed*/ true);
                self.app_event_tx.send(AppEvent::ExportTranscript {
                    destination: crate::app_event::TranscriptExportDestination::File(
                        PathBuf::from(trimmed),
                    ),
                });
            }
            SlashCommand::Cd => self.request_working_directory_change(trimmed),
            SlashCommand::Pwd => {
                self.add_error_message("Usage: /pwd".to_string());
            }
            SlashCommand::Usage => {
                if self.ensure_usage_command_available() {
                    match crate::analytics::TokenActivityView::parse(trimmed) {
                        Some(view) => self
                            .app_event_tx
                            .send(AppEvent::OpenAnalytics { view: Some(view) }),
                        None => self.add_error_message(
                            "Usage: /usage [daily|weekly|cumulative]".to_string(),
                        ),
                    }
                }
            }
            SlashCommand::Marathon => {
                let (subcommand, rest) = trimmed
                    .split_once(char::is_whitespace)
                    .unwrap_or((trimmed, ""));
                match subcommand.to_ascii_lowercase().as_str() {
                    "" => {
                        self.show_marathon_help();
                        self.request_marathon_status();
                    }
                    "status" if rest.trim().is_empty() => self.request_marathon_status(),
                    "export" if rest.trim().is_empty() => self.request_marathon_export(),
                    "export" => self.add_error_message("Usage: /marathon export".to_string()),
                    "on" | "enable" if rest.trim().is_empty() => {
                        self.request_marathon_enabled_set(true)
                    }
                    "off" | "disable" if rest.trim().is_empty() => {
                        self.request_marathon_enabled_set(false)
                    }
                    "auto-reset-expiry" => match rest.trim().to_ascii_lowercase().as_str() {
                        "on" | "enable" => {
                            self.app_event_tx
                                .send(AppEvent::MarathonAutoResetExpiryRequest {
                                    enabled: Some(true),
                                })
                        }
                        "off" | "disable" => {
                            self.app_event_tx
                                .send(AppEvent::MarathonAutoResetExpiryRequest {
                                    enabled: Some(false),
                                })
                        }
                        "status" | "" => self
                            .app_event_tx
                            .send(AppEvent::MarathonAutoResetExpiryRequest { enabled: None }),
                        _ => self.add_error_message(
                            "Usage: /marathon auto-reset-expiry [on|off|status]".to_string(),
                        ),
                    },
                    "auto-reset" | "autoreset" => match rest.trim().to_ascii_lowercase().as_str() {
                        "on" | "enable" => self.request_marathon_auto_reset_set(true),
                        "off" | "disable" => self.request_marathon_auto_reset_set(false),
                        "status" | "" => self.request_marathon_status(),
                        _ => self.add_error_message(
                            "Usage: /marathon auto-reset [on|off|status]".to_string(),
                        ),
                    },
                    "import" => {
                        let alias = rest.trim();
                        if alias.is_empty() {
                            self.add_error_message("Usage: /marathon import <alias>".to_string());
                        } else {
                            self.request_marathon_import(alias.to_string());
                        }
                    }
                    "login" => {
                        let mut parts = rest.split_whitespace();
                        let alias = parts.next().unwrap_or_default();
                        let mode = parts.next().map(str::to_ascii_lowercase);
                        let extra = parts.next();
                        if alias.is_empty() {
                            self.add_error_message(
                                "Usage: /marathon login <alias> [browser|device-code]".to_string(),
                            );
                        } else if extra.is_some() {
                            self.add_error_message(
                                "Usage: /marathon login <alias> [browser|device-code]".to_string(),
                            );
                        } else {
                            match mode.as_deref() {
                                None => self.request_marathon_login(alias.to_string()),
                                Some("browser" | "link") => self.request_marathon_login_with_mode(
                                    alias.to_string(),
                                    MarathonLoginMode::Browser,
                                ),
                                Some("device-code" | "device" | "auth-code") => self
                                    .request_marathon_login_with_mode(
                                        alias.to_string(),
                                        MarathonLoginMode::DeviceCode,
                                    ),
                                Some(_) => self.add_error_message(
                                    "Usage: /marathon login <alias> [browser|device-code]"
                                        .to_string(),
                                ),
                            }
                        }
                    }
                    "switch" => {
                        let target = rest.trim();
                        if target.is_empty() {
                            self.add_error_message(
                                "Usage: /marathon switch <account-id-or-alias>".to_string(),
                            );
                        } else {
                            self.request_marathon_switch(target.to_string());
                        }
                    }
                    _ => self.show_marathon_help(),
                }
            }
            SlashCommand::Voice => match trimmed.to_ascii_lowercase().as_str() {
                "settings" => self.app_event_tx.send(AppEvent::OpenRealtimeSettings),
                "mute" => self.app_event_tx.send(AppEvent::VoiceControl {
                    thread_id: self.thread_id(),
                    control: crate::app_event::VoiceControl::Mute,
                }),
                "stop" => self.app_event_tx.send(AppEvent::VoiceControl {
                    thread_id: self.thread_id(),
                    control: crate::app_event::VoiceControl::Stop,
                }),
                _ => self.add_error_message("Usage: /voice [settings|mute|stop]".to_string()),
            },
            SlashCommand::Ide => {
                self.handle_ide_command_args(trimmed);
            }
            SlashCommand::Mcp => {
                if trimmed.eq_ignore_ascii_case("verbose") {
                    self.add_mcp_output(McpServerStatusDetail::Full);
                } else if let Some((command, name)) = trimmed.split_once(' ')
                    && command.eq_ignore_ascii_case("login")
                    && !name.trim().is_empty()
                {
                    if let Some(thread_id) = self.thread_id {
                        // Keep the old name-only syntax intact, including spaces and quotes.
                        let (name, environment_id) = if name.split_whitespace().any(|word| {
                            word == "--environment" || word.starts_with("--environment=")
                        }) {
                            let args = match super::slash_command_args::parse_settings(
                                name,
                                SlashCommand::Mcp,
                            ) {
                                Ok(args) => args,
                                Err(error) => {
                                    self.add_error_message(error);
                                    return;
                                }
                            };
                            if args.positionals.is_empty() {
                                self.add_error_message(
                                    "Usage: /mcp login <name> [--environment <id>]".to_string(),
                                );
                                return;
                            }
                            (
                                args.positionals.join(" "),
                                args.value("--environment").map(str::to_owned),
                            )
                        } else {
                            (name.trim().to_string(), None)
                        };
                        self.app_event_tx.send(AppEvent::StartMcpLogin {
                            name,
                            environment_id,
                            thread_id,
                        });
                    } else {
                        self.add_error_message(
                            "MCP sign-in requires an active session.".to_string(),
                        );
                    }
                } else {
                    self.add_error_message(
                        "Usage: /mcp [verbose | login <name> [--environment <id>]]".to_string(),
                    );
                }
            }
            SlashCommand::Keymap => match trimmed.to_ascii_lowercase().as_str() {
                "" => self.open_keymap_picker(),
                "debug" => {
                    match crate::keymap::RuntimeKeymap::for_session(
                        &self.local_settings.tui.keymap,
                        self.local_settings.workspace_enabled(self.config_ref()),
                    ) {
                        Ok(runtime_keymap) => self.open_keymap_debug(&runtime_keymap),
                        Err(err) => {
                            self.add_error_message(format!(
                                "Invalid `tui.keymap` configuration: {err}"
                            ));
                        }
                    }
                }
                _ => self.add_error_message("Usage: /keymap [debug]".to_string()),
            },
            SlashCommand::Raw => match trimmed.to_ascii_lowercase().as_str() {
                "on" => {
                    self.set_raw_output_mode_and_notify(/*enabled*/ true);
                    self.emit_raw_output_mode_changed(/*enabled*/ true);
                }
                "off" => {
                    self.set_raw_output_mode_and_notify(/*enabled*/ false);
                    self.emit_raw_output_mode_changed(/*enabled*/ false);
                }
                _ => self.add_error_message(RAW_USAGE.to_string()),
            },
            SlashCommand::Rename if !trimmed.is_empty() => {
                if !self.ensure_thread_rename_allowed() {
                    return;
                }
                self.session_telemetry
                    .counter("codex.thread.rename", /*inc*/ 1, &[]);
                let Some(name) = normalize_thread_name(&args) else {
                    self.add_error_message("Thread name cannot be empty.".to_string());
                    return;
                };
                self.app_event_tx.set_thread_name(name);
            }
            SlashCommand::New if !trimmed.is_empty() => {
                self.show_session_checkout_picker(
                    ManagedWorktreeMode::New,
                    Some(trimmed.to_string()),
                );
            }
            SlashCommand::Clear if !trimmed.is_empty() => {
                self.app_event_tx.send(AppEvent::ClearUi {
                    name: Some(trimmed.to_string()),
                });
            }
            SlashCommand::Fork if !trimmed.is_empty() => {
                self.show_session_checkout_picker(
                    ManagedWorktreeMode::Fork,
                    Some(trimmed.to_string()),
                );
            }
            SlashCommand::Plan if !trimmed.is_empty() => {
                let plan_available = self.apply_plan_slash_command();
                let mut user_message = self.prepared_inline_user_message(
                    args,
                    text_elements,
                    local_images,
                    remote_image_urls,
                    mention_bindings,
                    source,
                );
                if !plan_available
                    || !self.is_session_configured()
                    || self.current_model().trim().is_empty()
                    || (!self.current_model_supports_images()
                        && (!user_message.local_images.is_empty()
                            || !user_message.remote_image_urls.is_empty()))
                {
                    const PLAN_PREFIX: &str = "/plan ";
                    user_message.text.insert_str(0, PLAN_PREFIX);
                    for element in &mut user_message.text_elements {
                        element.byte_range.start += PLAN_PREFIX.len();
                        element.byte_range.end += PLAN_PREFIX.len();
                    }
                }
                if !plan_available {
                    self.restore_user_message_to_composer(user_message);
                    return;
                }
                if self.is_session_configured() {
                    self.reasoning_buffer.clear();
                    self.reasoning_header = None;
                    self.reasoning_summary_parts.clear();
                    self.set_status_header(String::from("Working"));
                    self.submit_user_message_with_shell_escape_policy(
                        user_message,
                        ShellEscapePolicy::Disallow,
                    );
                } else {
                    self.queue_user_message_with_options(
                        user_message,
                        QueuedInputAction::ParseSlash,
                        Vec::new(),
                    );
                }
            }
            SlashCommand::Goal if !trimmed.is_empty() => {
                if !self.config.features.enabled(Feature::Goals) {
                    if source == SlashCommandDispatchSource::Live {
                        self.clear_live_goal_submission();
                    }
                    return;
                }
                enum GoalControlCommand {
                    Clear,
                    SetStatus(AppThreadGoalStatus),
                }
                let control_command = match trimmed.to_ascii_lowercase().as_str() {
                    "clear" => Some(GoalControlCommand::Clear),
                    "edit" => {
                        self.app_event_tx.send(AppEvent::OpenThreadGoalEditor {
                            thread_id: self.thread_id,
                        });
                        if source == SlashCommandDispatchSource::Live {
                            self.clear_live_goal_submission();
                        }
                        return;
                    }
                    "pause" => Some(GoalControlCommand::SetStatus(AppThreadGoalStatus::Paused)),
                    "resume" => Some(GoalControlCommand::SetStatus(AppThreadGoalStatus::Active)),
                    _ => None,
                };
                if let Some(command) = control_command {
                    let Some(thread_id) = self.thread_id else {
                        self.add_info_message(
                            GOAL_USAGE.to_string(),
                            Some(
                                "The session must start before you can change a goal.".to_string(),
                            ),
                        );
                        if source == SlashCommandDispatchSource::Live {
                            self.clear_live_goal_submission();
                        }
                        return;
                    };
                    match command {
                        GoalControlCommand::Clear => {
                            self.app_event_tx
                                .send(AppEvent::ClearThreadGoal { thread_id });
                        }
                        GoalControlCommand::SetStatus(status) => {
                            self.app_event_tx
                                .send(AppEvent::SetThreadGoalStatus { thread_id, status });
                        }
                    }
                    self.append_message_history_entry(format!("/goal {trimmed}"));
                    if source == SlashCommandDispatchSource::Live {
                        self.clear_live_goal_submission();
                    }
                    return;
                }
                let draft = GoalDraft {
                    objective: args,
                    text_elements,
                    pending_pastes,
                    local_images,
                    remote_image_urls,
                };
                let Some(thread_id) = self.thread_id else {
                    if source == SlashCommandDispatchSource::Live {
                        const GOAL_PREFIX: &str = "/goal ";
                        let text_elements = draft
                            .text_elements
                            .into_iter()
                            .map(|element| {
                                element.map_range(|range| ByteRange {
                                    start: range.start + GOAL_PREFIX.len(),
                                    end: range.end + GOAL_PREFIX.len(),
                                })
                            })
                            .collect();
                        self.queue_user_message_with_options(
                            UserMessage {
                                text: format!("{GOAL_PREFIX}{}", draft.objective),
                                local_images: draft.local_images,
                                remote_image_urls: draft.remote_image_urls,
                                text_elements,
                                mention_bindings: Vec::new(),
                            },
                            QueuedInputAction::ParseSlash,
                            draft.pending_pastes,
                        );
                        self.clear_live_goal_submission();
                    } else {
                        self.add_info_message(
                            GOAL_USAGE.to_string(),
                            Some("The session must start before you can set a goal.".to_string()),
                        );
                    }
                    return;
                };
                let history_objective = draft.objective.clone();
                self.app_event_tx.send(AppEvent::SetThreadGoalDraft {
                    thread_id,
                    draft,
                    mode: ThreadGoalSetMode::ConfirmIfExists,
                });
                self.append_message_history_entry(format!("/goal {history_objective}"));
                if source == SlashCommandDispatchSource::Live {
                    self.clear_live_goal_submission();
                }
            }
            SlashCommand::Side | SlashCommand::Btw if !trimmed.is_empty() => {
                let Some(parent_thread_id) = self.thread_id else {
                    let command = cmd.command();
                    self.add_error_message(format!(
                        "'/{command}' is unavailable before the session starts."
                    ));
                    return;
                };
                let user_message = self.prepared_inline_user_message(
                    args,
                    text_elements,
                    local_images,
                    remote_image_urls,
                    mention_bindings,
                    source,
                );
                self.request_side_conversation(parent_thread_id, Some(user_message));
            }
            SlashCommand::Review if !trimmed.is_empty() => {
                self.submit_op(AppCommand::review(ReviewTarget::Custom {
                    instructions: args,
                }));
            }
            SlashCommand::Resume if !trimmed.is_empty() => {
                self.app_event_tx
                    .send(AppEvent::ResumeSessionByIdOrName(args));
            }
            SlashCommand::Pets
                if matches!(
                    args.trim().to_ascii_lowercase().as_str(),
                    "disable" | "disabled" | "hide" | "hidden" | "off" | "none"
                ) =>
            {
                self.app_event_tx.send(AppEvent::PetDisabled);
            }
            SlashCommand::Pets if !trimmed.is_empty() => {
                self.select_pet_by_id(args);
            }
            _ => self.dispatch_command_from_source(cmd, source),
        }
        if source == SlashCommandDispatchSource::Live && cmd != SlashCommand::Goal {
            self.bottom_pane.drain_pending_submission_state();
        }
    }

    pub(super) fn submit_queued_slash_prompt(
        &mut self,
        queued_message: QueuedUserMessage,
    ) -> QueueDrain {
        let source = if queued_message.action == QueuedInputAction::PersistentCommand {
            if !self.persistent_mode_available() {
                self.add_error_message("Persistent mode is no longer available.".into());
                return QueueDrain::Continue;
            }
            SlashCommandDispatchSource::QueuedPersistent
        } else {
            SlashCommandDispatchSource::Queued
        };
        let QueuedUserMessage {
            user_message,
            pending_pastes,
            ..
        } = queued_message;
        let UserMessage {
            text,
            local_images,
            remote_image_urls,
            text_elements,
            mention_bindings,
        } = user_message;
        let Some((name, rest, rest_offset)) = parse_slash_name(&text) else {
            self.submit_user_message(UserMessage {
                text,
                local_images,
                remote_image_urls,
                text_elements,
                mention_bindings,
            });
            return QueueDrain::Stop;
        };

        if name.contains('/') {
            self.submit_user_message(UserMessage {
                text,
                local_images,
                remote_image_urls,
                text_elements,
                mention_bindings,
            });
            return QueueDrain::Stop;
        }

        let service_tier_commands = self.current_model_service_tier_commands();
        let mut flags = self.builtin_command_flags();
        if source == SlashCommandDispatchSource::Queued {
            // A catalog refresh must not turn a legacy command into a persistent alias.
            flags.persistent_command_description = None;
        }
        let Some(command) = find_slash_command(name, flags, &service_tier_commands) else {
            self.add_info_message(
                format!(
                    r#"Unrecognized command '/{name}'. Type "/" for a list of supported commands."#
                ),
                /*hint*/ None,
            );
            return QueueDrain::Continue;
        };

        if rest.is_empty() {
            return match command {
                SlashCommandItem::Builtin(cmd) => {
                    self.dispatch_command_from_source(cmd, source);
                    self.queued_command_drain_result(cmd)
                }
                SlashCommandItem::ServiceTier(command) => {
                    self.handle_service_tier_command_dispatch(command);
                    QueueDrain::Continue
                }
            };
        }

        // Literal prompts were separated at enqueue time. Keep queued goal
        // objectives as commands even if the model catalog has since changed.
        if !command.supports_inline_args() {
            self.submit_user_message(UserMessage {
                text,
                local_images,
                remote_image_urls,
                text_elements,
                mention_bindings,
            });
            return QueueDrain::Stop;
        }
        let SlashCommandItem::Builtin(cmd) = command else {
            self.submit_user_message(UserMessage {
                text,
                local_images,
                remote_image_urls,
                text_elements,
                mention_bindings,
            });
            return QueueDrain::Stop;
        };

        let trimmed_start = rest.trim_start();
        let leading_trimmed = rest.len().saturating_sub(trimmed_start.len());
        let trimmed_rest = trimmed_start.trim_end();
        let args_elements =
            slash_args_elements(trimmed_rest, rest_offset + leading_trimmed, &text_elements);
        self.dispatch_prepared_command_with_args(
            cmd,
            PreparedSlashCommandArgs {
                args: trimmed_rest.to_string(),
                text_elements: args_elements,
                pending_pastes,
                local_images,
                remote_image_urls,
                mention_bindings,
                source: SlashCommandDispatchSource::Queued,
            },
        );
        self.queued_command_drain_result(cmd)
    }

    pub(super) fn builtin_command_flags(&self) -> BuiltinCommandFlags {
        #[cfg(target_os = "windows")]
        let allow_elevate_sandbox = {
            let windows_sandbox_level = self.windows_sandbox_config.level();
            matches!(windows_sandbox_level, WindowsSandboxLevel::RestrictedToken)
                && self.windows_sandbox_local_server
                && self.windows_sandbox_host == crate::app::WindowsSandboxHost::Local
                && self
                    .windows_sandbox_config
                    .allows(WindowsSandboxSetupMode::Elevated)
        };
        #[cfg(not(target_os = "windows"))]
        let allow_elevate_sandbox = false;

        BuiltinCommandFlags {
            collaboration_modes_enabled: self.collaboration_modes_enabled(),
            connectors_enabled: self.connectors_enabled(),
            plugins_command_enabled: self.config.features.enabled(Feature::Plugins),
            token_activity_command_enabled: self.has_codex_backend_auth,
            goal_command_enabled: self.config.features.enabled(Feature::Goals),
            persistent_command_description: self.persistent_command_description(),
            pets_command_enabled: self.pets_enabled(),
            dots_enabled: self.config.features.enabled(Feature::TuiDots),
            service_tier_commands_enabled: !self.current_model_service_tier_commands().is_empty(),
            daybreak_command_description: self.daybreak_command_description(),
            voice_command_enabled: self.realtime_conversation_available_for_thread,
            worktrees_enabled: self.local_worktree_operations,
            allow_elevate_sandbox,
            side_conversation_active: self.active_side_conversation,
        }
    }

    fn request_marathon_status(&mut self) {
        self.app_event_tx.send(AppEvent::MarathonStatusRequest);
    }

    fn show_marathon_help(&mut self) {
        let current = match self.marathon_controller_status.as_ref() {
            Some(status) => {
                let state = if status.enabled {
                    "enabled"
                } else {
                    "disabled"
                };
                let active = status
                    .active_account_id
                    .as_deref()
                    .or(status.current_account_id.as_deref())
                    .unwrap_or("none");
                format!(
                    "Current: {state} · active account: {active} · accounts: {}",
                    status.accounts.len()
                )
            }
            None => "Current: checking native Marathon status…".to_string(),
        };
        let commands = [
            (
                "/marathon status",
                "Show accounts, credentials, and weekly quota",
            ),
            ("/marathon on | off", "Enable or disable account switching"),
            ("/marathon switch <alias>", "Switch to a saved account"),
            ("/marathon import <alias>", "Save the current account"),
            (
                "/marathon login <alias>",
                "Add an account with browser or device code",
            ),
            ("/marathon export", "Create an encrypted account backup"),
            (
                "/marathon auto-reset on|off|status",
                "Configure provider quota reset",
            ),
            (
                "/marathon auto-reset-expiry on|off|status",
                "Use banked resets 15 minutes before expiry (default off)",
            ),
        ];
        let command_width = commands
            .iter()
            .map(|(command, _)| command.len())
            .max()
            .unwrap_or(0);
        let mut lines = vec![
            Line::from("CodexMarathon".bold().cyan()),
            Line::from("Native account continuity, built into Codex.".dim()),
            Line::from(vec!["Status  ".bold(), current.into()]),
            Line::from(""),
            Line::from("Commands".bold()),
        ];
        lines.extend(commands.into_iter().map(|(command, description)| {
            Line::from(vec![
                format!("  {command:<command_width$}  ").cyan(),
                description.dim(),
            ])
        }));
        lines.extend([
            Line::from(""),
            Line::from(vec![
                "Tip  ".bold(),
                "Start with ".into(),
                "/marathon import <alias>".cyan(),
                ". device code works on headless servers.".into(),
            ]),
            Line::from("No separate codexmarathon command is required.".dim()),
        ]);
        self.add_plain_history_lines(lines);
    }

    fn request_marathon_enabled_set(&mut self, enabled: bool) {
        self.app_event_tx
            .send(AppEvent::MarathonEnabledSetRequest { enabled });
    }

    fn request_marathon_auto_reset_set(&mut self, enabled: bool) {
        self.add_info_message(
            format!(
                "Native Marathon automatic provider quota reset {}…",
                if enabled { "enabled" } else { "disabled" }
            ),
            /*hint*/ None,
        );
        self.app_event_tx
            .send(AppEvent::MarathonAutoResetSetRequest { enabled });
    }

    fn request_marathon_import(&mut self, alias: String) {
        self.add_info_message(
            format!("CodexMarathon: saving the current account as {alias}…"),
            /*hint*/ None,
        );
        self.app_event_tx
            .send(AppEvent::MarathonImportRequest { alias });
    }

    fn request_marathon_login(&mut self, alias: String) {
        let browser_alias = alias.clone();
        let device_alias = alias.clone();
        self.bottom_pane.show_selection_view(SelectionViewParams {
            title: Some(format!("Login Marathon account `{alias}`")),
            subtitle: Some(
                "Choose how to complete ChatGPT sign-in. Device code works on headless servers."
                    .to_string(),
            ),
            footer_hint: Some(standard_popup_hint_line()),
            initial_selected_idx: Some(0),
            items: vec![
                SelectionItem {
                    name: "Browser link".to_string(),
                    description: Some(
                        "Open the sign-in link in a browser on this machine".to_string(),
                    ),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::MarathonLoginRequest {
                            alias: browser_alias.clone(),
                            mode: MarathonLoginMode::Browser,
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Device / auth code".to_string(),
                    description: Some(
                        "Show a URL and one-time code for another machine to complete".to_string(),
                    ),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::MarathonLoginRequest {
                            alias: device_alias.clone(),
                            mode: MarathonLoginMode::DeviceCode,
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
    }

    fn request_marathon_login_with_mode(&mut self, alias: String, mode: MarathonLoginMode) {
        self.add_info_message(
            format!("Native Marathon login starting for `{alias}`…"),
            /*hint*/ None,
        );
        self.app_event_tx
            .send(AppEvent::MarathonLoginRequest { alias, mode });
    }

    fn request_marathon_switch(&mut self, target: String) {
        self.add_info_message(
            format!("CodexMarathon: requesting switch to {target}…"),
            /*hint*/ None,
        );
        self.app_event_tx
            .send(AppEvent::MarathonSwitchRequest { target });
    }

    pub(crate) fn on_marathon_status_result(
        &mut self,
        result: Result<crate::marathon_control::MarathonStatus, String>,
    ) {
        match result {
            Ok(status) => {
                self.marathon_controller_status = Some(status.clone());
                self.refresh_status_line();
                self.add_marathon_controller_status(status);
            }
            Err(error) => {
                self.marathon_controller_status = None;
                self.refresh_status_line();
                self.add_error_message(format!("CodexMarathon native service unavailable: {error}"))
            }
        }
    }

    pub(crate) fn on_marathon_enabled_set_result(
        &mut self,
        enabled: bool,
        result: Result<crate::marathon_control::MarathonEnabledSetResult, String>,
    ) {
        match result {
            Ok(response) => {
                if let Some(status) = self.marathon_controller_status.as_mut() {
                    status.enabled = response.enabled;
                }
                self.refresh_status_line();
                self.add_info_message(
                    format!(
                        "CodexMarathon: {}.",
                        if response.enabled {
                            "enabled"
                        } else {
                            "disabled"
                        }
                    ),
                    /*hint*/ None,
                );
            }
            Err(error) => self.add_error_message(format!(
                "CodexMarathon: could not {} service: {error}",
                if enabled { "enable" } else { "disable" }
            )),
        }
    }

    pub(crate) fn on_marathon_auto_reset_expiry_result(
        &mut self,
        result: Result<codex_app_server_protocol::MarathonAutoResetExpiryStatusResponse, String>,
    ) {
        match result {
            Ok(response) => {
                self.add_info_message(format!(
                    "Banked reset expiry automation: {} (effective: {}, executor: {}, lead time: 15 minutes). Next attempt: {}.",
                    if response.enabled { "enabled" } else { "disabled" },
                    if response.effective_enabled { "enabled" } else { "disabled" },
                    if response.executor_available { "available" } else { "unavailable" },
                    response.next_attempt_at.as_deref().unwrap_or("none")), None);
                for job in &response.jobs {
                    self.add_info_message(
                        format!(
                            "{} / {}: {} (expiry: {}, attempts: {}, next retry: {}, result: {}).",
                            job.account_id,
                            job.credit_id,
                            job.state,
                            job.expires_at,
                            job.attempt,
                            job.next_attempt_at.as_deref().unwrap_or("none"),
                            job.diagnostic_code.as_deref().unwrap_or("none")
                        ),
                        None,
                    );
                }
                if let Some(status) = self.marathon_controller_status.as_mut() {
                    status.auto_reset_expiry = Some(response.into());
                }
                self.refresh_status_line();
            }
            Err(error) => {
                self.add_error_message(format!("Banked reset expiry automation: {error}"))
            }
        }
    }

    pub(crate) fn on_marathon_auto_reset_set_result(
        &mut self,
        enabled: bool,
        result: Result<codex_app_server_protocol::MarathonAutoResetSetResponse, String>,
    ) {
        match result {
            Ok(response) => {
                if let Some(status) = self.marathon_controller_status.as_mut() {
                    status.auto_reset_enabled = response.enabled;
                    status.auto_reset_phase = response.phase.clone();
                    status.auto_reset_last_error = None;
                }
                self.refresh_status_line();
                self.add_info_message(
                    format!(
                        "Native Marathon automatic provider quota reset is {} (phase: {}).",
                        if response.enabled {
                            "enabled"
                        } else {
                            "disabled"
                        },
                        response.phase
                    ),
                    /*hint*/ None,
                );
            }
            Err(error) => self.add_error_message(format!(
                "Native Marathon automatic quota reset could not be {}: {error}",
                if enabled { "enabled" } else { "disabled" }
            )),
        }
    }

    pub(crate) fn on_marathon_switch_result(
        &mut self,
        target: String,
        result: Result<crate::marathon_control::MarathonSwitchResult, String>,
    ) {
        match result {
            Ok(result)
                if result.outcome
                    == codex_app_server_protocol::MarathonSwitchOutcome::Committed =>
            {
                let account = result.account_id.unwrap_or(target.clone());
                self.add_info_message(
                    format!("CodexMarathon: switched to {account}."),
                    /*hint*/ None,
                );
            }
            Ok(result) => {
                let outcome = match result.outcome {
                    codex_app_server_protocol::MarathonSwitchOutcome::Rejected => "was rejected",
                    codex_app_server_protocol::MarathonSwitchOutcome::Deferred => {
                        "is waiting for active turns to finish"
                    }
                    codex_app_server_protocol::MarathonSwitchOutcome::Committed => "completed",
                };
                let reason = result
                    .reason
                    .map(|reason| format!(": {reason}"))
                    .unwrap_or_default();
                self.add_error_message(format!(
                    "CodexMarathon: switch to {target} {outcome}{reason}."
                ));
            }
            Err(error) => {
                self.add_error_message(format!("CodexMarathon: switch to {target} failed: {error}"))
            }
        }
    }

    pub(crate) fn on_marathon_import_result(
        &mut self,
        alias: String,
        result: Result<crate::marathon_control::MarathonImportResult, String>,
    ) {
        match result {
            Ok(result) => {
                self.add_info_message(
                    format!(
                        "CodexMarathon: imported {alias} ({}) as the active account.",
                        result.account_id
                    ),
                    /*hint*/ None,
                );
                self.request_marathon_status();
            }
            Err(error) => {
                self.add_error_message(format!("CodexMarathon: import of {alias} failed: {error}"))
            }
        }
    }

    pub(crate) fn on_marathon_login_result(
        &mut self,
        alias: String,
        result: Result<codex_app_server_protocol::LoginAccountResponse, String>,
    ) {
        match result {
            Ok(codex_app_server_protocol::LoginAccountResponse::Chatgpt { login_id, auth_url }) => {
                self.pending_marathon_login = Some(PendingMarathonLogin {
                    login_id,
                    alias: alias.clone(),
                    completed: false,
                });
                self.add_info_message(
                    format!(
                        "Native Marathon login for `{alias}`: finish sign-in at this browser link. The account will be saved automatically when login completes.\n{auth_url}"
                    ),
                    /*hint*/ None,
                );
            }
            Ok(codex_app_server_protocol::LoginAccountResponse::ChatgptDeviceCode {
                login_id,
                verification_url,
                user_code,
            }) => {
                self.pending_marathon_login = Some(PendingMarathonLogin {
                    login_id,
                    alias: alias.clone(),
                    completed: false,
                });
                self.add_info_message(
                    format!(
                        "Native Marathon login for `{alias}`: open {verification_url} on another machine and enter one-time code {user_code}. The account will be saved automatically when login completes."
                    ),
                    /*hint*/ None,
                );
            }
            Ok(_) => self.add_info_message(
                format!("Native Marathon login completed for `{alias}`; saving the account…"),
                /*hint*/ None,
            ),
            Err(error) => {
                self.add_error_message(format!("CodexMarathon: login for {alias} failed: {error}"))
            }
        }
    }

    pub(crate) fn on_marathon_login_completed(
        &mut self,
        notification: codex_app_server_protocol::AccountLoginCompletedNotification,
    ) {
        let Some(pending) = self.pending_marathon_login.as_mut() else {
            return;
        };
        if notification.login_id.as_deref() != Some(pending.login_id.as_str()) {
            return;
        }
        if notification.success {
            pending.completed = true;
        } else {
            let alias = pending.alias.clone();
            self.pending_marathon_login = None;
            self.add_error_message(format!(
                "Native Marathon login for `{alias}` failed{}.",
                notification
                    .error
                    .map(|error| format!(": {error}"))
                    .unwrap_or_default()
            ));
        }
    }

    /// The app-server emits AccountUpdated after AuthManager reloads the new
    /// credentials. Only then is it safe to snapshot the identity under the
    /// requested Marathon alias.
    pub(crate) fn on_marathon_account_updated(&mut self) {
        let Some(pending) = self.pending_marathon_login.as_ref() else {
            return;
        };
        if !pending.completed {
            return;
        }
        let alias = pending.alias.clone();
        self.pending_marathon_login = None;
        self.add_info_message(
            format!("Native Marathon login completed for `{alias}`; saving account…"),
            /*hint*/ None,
        );
        self.app_event_tx
            .send(AppEvent::MarathonImportRequest { alias });
    }

    fn add_marathon_controller_status(&mut self, status: crate::marathon_control::MarathonStatus) {
        let service_state = if status.enabled {
            "enabled"
        } else {
            "disabled"
        };
        let active = status
            .active_account_id
            .as_deref()
            .or(status.current_account_id.as_deref())
            .unwrap_or("none")
            .to_string();
        let mut lines = vec![
            Line::from("CodexMarathon status".bold().cyan()),
            Line::from(vec![
                "Service  ".bold(),
                if status.enabled {
                    service_state.green()
                } else {
                    service_state.yellow()
                },
                "    Active  ".bold(),
                active.clone().cyan(),
                "    Turns  ".bold(),
                status.active_turn_count.to_string().into(),
            ]),
            Line::from(vec![
                "Auto reset  ".bold(),
                if status.auto_reset_enabled {
                    "enabled".green()
                } else {
                    "disabled".yellow()
                },
                format!(" ({})", status.auto_reset_phase).dim(),
                "    Auth generation  ".bold(),
                status.auth_generation.to_string().into(),
            ]),
        ];
        lines.push(Line::from(match &status.auto_reset_expiry {
            Some(expiry) => format!(
                "Banked reset expiry  {} (effective: {}, executor: {}, lead time: 15 minutes)",
                if expiry.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                if expiry.effective_enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                if expiry.executor_available {
                    "available"
                } else {
                    "unavailable"
                }
            ),
            None => "Banked reset expiry  daemon unavailable".to_string(),
        }));
        if let Some(error) = status.auto_reset_last_error.as_deref() {
            lines.push(Line::from(vec![
                "Last reset  ".bold(),
                error.to_string().red(),
            ]));
        }
        if status.accounts.is_empty() {
            lines.push(Line::from("No accounts configured.".yellow()));
        } else {
            let account_width = status
                .accounts
                .iter()
                .map(|account| {
                    if account.alias.is_empty() {
                        account.account_id.len()
                    } else {
                        account.alias.len()
                    }
                })
                .max()
                .unwrap_or(7)
                .max("ACCOUNT".len());
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                format!("  {:<account_width$}  ", "ACCOUNT").bold(),
                format!(
                    "{:<8}  {:<10}  {:<12}  {}",
                    "ACTIVE", "CREDENTIAL", "HEALTH", "WEEKLY LEFT"
                )
                .bold(),
            ]));
            lines.push(Line::from(
                format!(
                    "  {}  --------  ----------  ------------  -----------",
                    "-".repeat(account_width)
                )
                .dim(),
            ));
            for account in status.accounts {
                let name = if account.alias.is_empty() {
                    account.account_id.clone()
                } else {
                    account.alias.clone()
                };
                let is_active =
                    status.current_account_id.as_deref() == Some(account.account_id.as_str());
                let active_text = if is_active { "yes" } else { "no" };
                let credential = if account.credential_present {
                    "present"
                } else {
                    "missing"
                };
                let health = if account.credential_health.is_empty() {
                    "unknown"
                } else {
                    account.credential_health.as_str()
                };
                let weekly = account
                    .weekly_quota_remaining_percent
                    .map(|remaining| format!("{remaining:.0}%"))
                    .unwrap_or_else(|| "—".to_string());
                lines.push(Line::from(vec![
                    format!("  {name:<account_width$}  ").cyan(),
                    if is_active {
                        format!("{active_text:<8}  ").green().bold()
                    } else {
                        format!("{active_text:<8}  ").yellow()
                    },
                    if account.credential_present {
                        format!("{credential:<10}  ").green()
                    } else {
                        format!("{credential:<10}  ").red()
                    },
                    if health.eq_ignore_ascii_case("healthy") {
                        format!("{health:<12}  ").green()
                    } else if health.eq_ignore_ascii_case("unknown") {
                        format!("{health:<12}  ").yellow()
                    } else {
                        format!("{health:<12}  ").red()
                    },
                    weekly.into(),
                ]));
            }
        }
        self.add_plain_history_lines(lines);
    }

    fn ensure_usage_command_available(&mut self) -> bool {
        if self.has_codex_backend_auth {
            return true;
        }
        self.add_error_message(USAGE_CHATGPT_LOGIN_REQUIRED.to_string());
        false
    }

    fn queued_command_drain_result(&self, cmd: SlashCommand) -> QueueDrain {
        if self.is_user_turn_pending_or_running()
            || (!self.bottom_pane.no_modal_or_popup_active()
                && self.bottom_pane.active_view_id() != Some(crate::bottom_pane::STATUS_VIEW_ID))
        {
            return QueueDrain::Stop;
        }
        match cmd {
            SlashCommand::Ide
            | SlashCommand::Status
            | SlashCommand::Marathon
            | SlashCommand::Daemon
            | SlashCommand::Rc
            | SlashCommand::Pwd
            | SlashCommand::Usage
            | SlashCommand::DebugConfig
            | SlashCommand::Ps
            | SlashCommand::Stop
            | SlashCommand::MemoryDrop
            | SlashCommand::MemoryUpdate
            | SlashCommand::Mcp
            | SlashCommand::Apps
            | SlashCommand::Plugins
            | SlashCommand::Rollout
            | SlashCommand::Copy
            | SlashCommand::Raw
            | SlashCommand::Vim
            | SlashCommand::Daybreak
            | SlashCommand::Diff
            | SlashCommand::App
            | SlashCommand::Rename
            | SlashCommand::Voice
            | SlashCommand::Recap
            | SlashCommand::TestApproval => QueueDrain::Continue,
            SlashCommand::Cd => match self.thread_id {
                Some(thread_id) if self.can_change_working_directory(thread_id) => QueueDrain::Stop,
                _ => QueueDrain::Continue,
            },
            SlashCommand::Worktree => {
                if self.managed_worktree_available() {
                    QueueDrain::Stop
                } else {
                    QueueDrain::Continue
                }
            }
            // Rejected mode commands won't open settings to restart the queue.
            SlashCommand::Goal | SlashCommand::Persistent if self.active_side_conversation => {
                QueueDrain::Continue
            }
            SlashCommand::Feedback
            | SlashCommand::Warnings
            | SlashCommand::Export
            | SlashCommand::New
            | SlashCommand::Archive
            | SlashCommand::Delete
            | SlashCommand::Clear
            | SlashCommand::Resume
            | SlashCommand::Fork
            | SlashCommand::Init
            | SlashCommand::Compact
            | SlashCommand::Review
            | SlashCommand::Model
            | SlashCommand::Presets
            | SlashCommand::Plan
            | SlashCommand::Goal
            | SlashCommand::Persistent
            | SlashCommand::Side
            | SlashCommand::Btw
            | SlashCommand::Keymap
            | SlashCommand::Dot
            | SlashCommand::Agents
            | SlashCommand::MultiAgents
            | SlashCommand::Permissions
            | SlashCommand::ElevateSandbox
            | SlashCommand::Experimental
            | SlashCommand::AutoReview
            | SlashCommand::Memories
            | SlashCommand::Quit
            | SlashCommand::Exit
            | SlashCommand::Logout
            | SlashCommand::Mention
            | SlashCommand::Skills
            | SlashCommand::Import
            | SlashCommand::Hooks
            | SlashCommand::Title
            | SlashCommand::Statusline
            | SlashCommand::Config
            | SlashCommand::Theme
            | SlashCommand::Tui
            | SlashCommand::Pets => QueueDrain::Stop,
        }
    }

    fn ensure_slash_command_allowed_in_side_conversation(&mut self, cmd: SlashCommand) -> bool {
        if !self.active_side_conversation || cmd.available_in_side_conversation() {
            return true;
        }
        self.add_error_message(format!(
            "'/{}' is unavailable in side conversations. {SIDE_SLASH_COMMAND_UNAVAILABLE_HINT}",
            cmd.command()
        ));
        if !cmd.requires_dispatch_validation()
            && !matches!(cmd, SlashCommand::Persistent | SlashCommand::Goal)
        {
            self.bottom_pane.drain_pending_submission_state();
        }
        false
    }

    fn ensure_side_command_allowed_outside_review(&mut self, cmd: SlashCommand) -> bool {
        if !matches!(cmd, SlashCommand::Side | SlashCommand::Btw) || !self.review.is_review_mode {
            return true;
        }

        let command = cmd.command();
        self.add_error_message(format!(
            "'/{command}' is unavailable while code review is running."
        ));
        self.bottom_pane.drain_pending_submission_state();
        false
    }
}
