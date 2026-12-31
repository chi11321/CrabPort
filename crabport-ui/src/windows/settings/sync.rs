//! Settings → Sync pane: S3-compatible end-to-end encrypted configuration sync
//! with connection testing, manual/auto sync, and interactive conflict
//! resolution (Smart Merge / Use Remote / Use Local).

use chrono::{Local, TimeZone};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::input::{InputEvent, InputState};

use crabport_core::config;
use crabport_core::store::{SECRET_S3_ACCESS_SECRET, SECRET_SYNC_PASSPHRASE};
use crabport_core::sync::{
    ResolveStrategy, SnapshotSummary, SyncConflict, SyncOutcome, force_pull, force_push,
    local_status, resolve_conflict, sync_now, test_connection,
};
use crabport_core::t;

use crate::app_state::AppState;
use crate::color::{
    border, input_border_focused, surface_hover, term_green, term_red, term_yellow, text_muted,
    text_primary,
};
use crate::components::button::Button;
use crate::components::input::StyledInput;
use crate::components::progress::neural_matrix_loader;
use crate::components::settings_section::Section;
use crate::components::switch::Switch;
use crate::motion::RADIUS_MD;

use super::{SettingsTab, SettingsWindow, settings_page_title};

pub(super) struct SyncPaneState {
    endpoint_input: Entity<InputState>,
    region_input: Entity<InputState>,
    bucket_input: Entity<InputState>,
    object_key_input: Entity<InputState>,
    access_key_input: Entity<InputState>,
    secret_key_input: Entity<InputState>,
    passphrase_input: Entity<InputState>,
    busy: bool,
    last_synced_at: Option<i64>,
    status_message: Option<(bool, String)>,
    pending_conflict: Option<SyncConflict>,
}

impl SyncPaneState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let cfg = config::snapshot().sync;
        let (secret_val, pass_val, last_synced_at) = {
            let store = AppState::store(cx);
            let s = store.lock();
            (
                s.sync_secret(SECRET_S3_ACCESS_SECRET)
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                s.sync_secret(SECRET_SYNC_PASSPHRASE)
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                local_status(&s).last_synced_at,
            )
        };

        let endpoint_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder(t!("window.settings.sync.endpoint_placeholder").to_string());
            s.set_value(cfg.endpoint.clone(), window, cx);
            s
        });
        cx.subscribe(&endpoint_input, |_this, input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                let val = input.read(cx).value().to_string();
                let _ = config::update(|c| c.sync.endpoint = val);
            }
        })
        .detach();

        let region_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder(t!("window.settings.sync.region_placeholder").to_string());
            s.set_value(cfg.region.clone(), window, cx);
            s
        });
        cx.subscribe(&region_input, |_this, input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                let val = input.read(cx).value().to_string();
                let _ = config::update(|c| c.sync.region = val);
            }
        })
        .detach();

        let bucket_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder(t!("window.settings.sync.bucket_placeholder").to_string());
            s.set_value(cfg.bucket.clone(), window, cx);
            s
        });
        cx.subscribe(&bucket_input, |_this, input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                let val = input.read(cx).value().to_string();
                let _ = config::update(|c| c.sync.bucket = val);
            }
        })
        .detach();

        let object_key_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder(t!("window.settings.sync.object_key_placeholder").to_string());
            s.set_value(cfg.object_key.clone(), window, cx);
            s
        });
        cx.subscribe(&object_key_input, |_this, input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                let val = input.read(cx).value().to_string();
                let _ = config::update(|c| c.sync.object_key = val);
            }
        })
        .detach();

        let access_key_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder(t!("window.settings.sync.access_key_placeholder").to_string());
            s.set_value(cfg.access_key_id.clone(), window, cx);
            s
        });
        cx.subscribe(&access_key_input, |_this, input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                let val = input.read(cx).value().to_string();
                let _ = config::update(|c| c.sync.access_key_id = val);
            }
        })
        .detach();

        let secret_key_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .masked(true)
                .placeholder(t!("window.settings.sync.secret_key_placeholder").to_string());
            s.set_value(secret_val, window, cx);
            s
        });
        cx.subscribe(&secret_key_input, |_this, input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                let val = input.read(cx).value().to_string();
                let _ = AppState::store(cx)
                    .lock()
                    .set_sync_secret(SECRET_S3_ACCESS_SECRET, &val);
            }
        })
        .detach();

        let passphrase_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .masked(true)
                .placeholder(t!("window.settings.sync.passphrase_placeholder").to_string());
            s.set_value(pass_val, window, cx);
            s
        });
        cx.subscribe(&passphrase_input, |_this, input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                let val = input.read(cx).value().to_string();
                let _ = AppState::store(cx)
                    .lock()
                    .set_sync_secret(SECRET_SYNC_PASSPHRASE, &val);
            }
        })
        .detach();

        Self {
            endpoint_input,
            region_input,
            bucket_input,
            object_key_input,
            access_key_input,
            secret_key_input,
            passphrase_input,
            busy: false,
            last_synced_at,
            status_message: None,
            pending_conflict: None,
        }
    }
}

#[derive(Clone, Copy)]
enum SyncAction {
    TestConnection,
    SyncNow,
    ForcePush,
    ForcePull,
    Resolve(ResolveStrategy),
}

fn format_timestamp(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn format_summary_line(s: &SnapshotSummary) -> String {
    t!(
        "window.settings.sync.summary_counts",
        hosts = s.hosts,
        credentials = s.credentials,
        tunnels = s.tunnels,
        snippets = s.snippets,
        themes = s.themes,
        commands = s.commands,
    )
    .to_string()
}

impl SettingsWindow {
    fn trigger_sync_action(&mut self, action: SyncAction, cx: &mut Context<Self>) {
        if self.sync_state.busy {
            return;
        }
        let cfg = config::snapshot().sync;
        let store = AppState::store(cx);
        let conflict_arg = match action {
            SyncAction::Resolve(_) => self.sync_state.pending_conflict.clone(),
            _ => None,
        };

        self.sync_state.busy = true;
        self.sync_state.status_message = None;
        if !matches!(action, SyncAction::Resolve(_)) {
            self.sync_state.pending_conflict = None;
        }
        cx.notify();

        let weak = cx.entity().downgrade();
        cx.spawn(async move |_this, cx| {
            enum WorkerResult {
                TestOk(Option<u64>),
                Outcome(SyncOutcome),
                Err(String),
            }

            let result = smol::unblock(move || {
                let res = match action {
                    SyncAction::TestConnection => match test_connection(&cfg, &store) {
                        Ok(meta) => WorkerResult::TestOk(meta.map(|m| m.content_length)),
                        Err(e) => WorkerResult::Err(e.to_string()),
                    },
                    SyncAction::SyncNow => match sync_now(&cfg, &store) {
                        Ok(o) => WorkerResult::Outcome(o),
                        Err(e) => WorkerResult::Err(e.to_string()),
                    },
                    SyncAction::ForcePush => match force_push(&cfg, &store) {
                        Ok(o) => WorkerResult::Outcome(o),
                        Err(e) => WorkerResult::Err(e.to_string()),
                    },
                    SyncAction::ForcePull => match force_pull(&cfg, &store) {
                        Ok(o) => WorkerResult::Outcome(o),
                        Err(e) => WorkerResult::Err(e.to_string()),
                    },
                    SyncAction::Resolve(strategy) => {
                        let Some(c) = conflict_arg else {
                            return (WorkerResult::Err("no pending conflict".into()), None);
                        };
                        match resolve_conflict(&cfg, &store, &c, strategy) {
                            Ok(o) => WorkerResult::Outcome(o),
                            Err(e) => WorkerResult::Err(e.to_string()),
                        }
                    }
                };
                let last_synced_at = local_status(&store.lock()).last_synced_at;
                (res, last_synced_at)
            })
            .await;

            let (result, last_synced_at) = result;

            let _ = cx.update(|cx| {
                let mut should_reload_app = false;
                let _ = weak.update(cx, |this, cx| {
                    this.sync_state.busy = false;
                    if last_synced_at.is_some() {
                        this.sync_state.last_synced_at = last_synced_at;
                    }
                    match result {
                        WorkerResult::TestOk(Some(bytes)) => {
                            let kb = (bytes as f64 / 1024.0).max(0.1);
                            this.sync_state.status_message = Some((
                                false,
                                t!(
                                    "window.settings.sync.test_ok_existing",
                                    size = format!("{kb:.1} KB")
                                )
                                .to_string(),
                            ));
                        }
                        WorkerResult::TestOk(None) => {
                            this.sync_state.status_message = Some((
                                false,
                                t!("window.settings.sync.test_ok_empty").to_string(),
                            ));
                        }
                        WorkerResult::Outcome(SyncOutcome::UpToDate(_)) => {
                            this.sync_state.pending_conflict = None;
                            this.sync_state.status_message = Some((
                                false,
                                t!("window.settings.sync.status_up_to_date").to_string(),
                            ));
                        }
                        WorkerResult::Outcome(SyncOutcome::Pushed(_)) => {
                            this.sync_state.pending_conflict = None;
                            this.sync_state.status_message = Some((
                                false,
                                t!("window.settings.sync.status_pushed").to_string(),
                            ));
                        }
                        WorkerResult::Outcome(SyncOutcome::Pulled(_)) => {
                            this.sync_state.pending_conflict = None;
                            this.sync_state.status_message = Some((
                                false,
                                t!("window.settings.sync.status_pulled").to_string(),
                            ));
                            should_reload_app = true;
                        }
                        WorkerResult::Outcome(SyncOutcome::Merged(_)) => {
                            this.sync_state.pending_conflict = None;
                            this.sync_state.status_message = Some((
                                false,
                                t!("window.settings.sync.status_merged").to_string(),
                            ));
                            should_reload_app = true;
                        }
                        WorkerResult::Outcome(SyncOutcome::Conflict(conflict)) => {
                            this.sync_state.pending_conflict = Some(*conflict);
                            this.sync_state.status_message = None;
                        }
                        WorkerResult::Err(msg) => {
                            this.sync_state.status_message = Some((true, msg));
                        }
                    }
                    cx.notify();
                });

                if should_reload_app {
                    AppState::notify_sync_applied(cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn render_sync_pane(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let handle = cx.entity().clone();
        let cfg = config::snapshot().sync;
        let busy = self.sync_state.busy;
        let status_msg = self.sync_state.status_message.clone();
        let conflict = self.sync_state.pending_conflict.clone();

        let last_synced_label = self
            .sync_state
            .last_synced_at
            .map(format_timestamp)
            .unwrap_or_else(|| t!("window.settings.sync.never_synced").to_string());

        let action_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                Button::action(
                    "settings-sync-now",
                    t!("window.settings.sync.action_sync_now").to_string(),
                )
                .primary()
                .disabled(busy)
                .on_click({
                    let h = handle.clone();
                    move |_, _, cx| {
                        h.update(cx, |this, cx| {
                            this.trigger_sync_action(SyncAction::SyncNow, cx);
                        });
                    }
                }),
            )
            .child(
                Button::action(
                    "settings-sync-push",
                    t!("window.settings.sync.action_push").to_string(),
                )
                .disabled(busy)
                .on_click({
                    let h = handle.clone();
                    move |_, _, cx| {
                        h.update(cx, |this, cx| {
                            this.trigger_sync_action(SyncAction::ForcePush, cx);
                        });
                    }
                }),
            )
            .child(
                Button::action(
                    "settings-sync-pull",
                    t!("window.settings.sync.action_pull").to_string(),
                )
                .disabled(busy)
                .on_click({
                    let h = handle.clone();
                    move |_, _, cx| {
                        h.update(cx, |this, cx| {
                            this.trigger_sync_action(SyncAction::ForcePull, cx);
                        });
                    }
                }),
            )
            .child(
                Button::action(
                    "settings-sync-test",
                    t!("window.settings.sync.action_test").to_string(),
                )
                .disabled(busy)
                .on_click({
                    let h = handle.clone();
                    move |_, _, cx| {
                        h.update(cx, |this, cx| {
                            this.trigger_sync_action(SyncAction::TestConnection, cx);
                        });
                    }
                }),
            );

        div().size_full().flex().flex_col().child(
            crate::components::scroll::ScrollView::new("settings-sync-scroll")
                .flex_1()
                .min_h_0()
                .content_style(|d| d.px_6().py_5().flex().flex_col().gap_5())
                .child(settings_page_title(SettingsTab::Sync.label()))
                // --- Status & Actions ---
                .child(
                    Section::new()
                        .header(t!("window.settings.sync.section_actions"))
                        .desc(t!("window.settings.sync.scope_desc"))
                        .field(
                            t!("window.settings.sync.last_synced").to_string(),
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .when(busy, |el| {
                                    el.child(neural_matrix_loader(
                                        "settings-sync-loader",
                                        12.0,
                                        input_border_focused(),
                                    ))
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(text_muted()))
                                        .child(if busy {
                                            t!("window.settings.sync.status_syncing").to_string()
                                        } else {
                                            last_synced_label
                                        }),
                                ),
                        )
                        .bare(action_row)
                        .when_some(status_msg, |sec, (is_err, msg)| {
                            let color = if is_err { term_red() } else { term_green() };
                            sec.bare(
                                div()
                                    .w_full()
                                    .px_3()
                                    .py_2()
                                    .rounded(RADIUS_MD)
                                    .bg(rgba((color << 8) | 0x18))
                                    .border_1()
                                    .border_color(rgba((color << 8) | 0x44))
                                    .text_xs()
                                    .text_color(rgb(color))
                                    .child(msg),
                            )
                        }),
                )
                // --- Conflict Resolution Card ---
                .when_some(conflict, |el, conflict| {
                    let amber = term_yellow();
                    let local_ts = format_timestamp(conflict.local_summary.exported_at);
                    let remote_ts = format_timestamp(conflict.remote_summary.exported_at);
                    el.child(
                        div()
                            .w_full()
                            .p_4()
                            .rounded(RADIUS_MD)
                            .bg(rgba((amber << 8) | 0x12))
                            .border_1()
                            .border_color(rgba((amber << 8) | 0x55))
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        svg()
                                            .path("icons/circle-alert.svg")
                                            .size(px(15.0))
                                            .text_color(rgb(amber)),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(text_primary()))
                                            .child(
                                                t!("window.settings.sync.conflict_title")
                                                    .to_string(),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(text_muted()))
                                    .child(t!("window.settings.sync.conflict_desc").to_string()),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .p_3()
                                    .rounded(RADIUS_MD)
                                    .bg(rgb(surface_hover()))
                                    .border_1()
                                    .border_color(rgb(border()))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(text_primary()))
                                                    .child(format!(
                                                        "{} ({local_ts})",
                                                        t!("window.settings.sync.conflict_local")
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(text_muted()))
                                                    .child(format_summary_line(
                                                        &conflict.local_summary,
                                                    )),
                                            ),
                                    )
                                    .child(div().w_full().h_px().bg(rgb(border())))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(text_primary()))
                                                    .child(format!(
                                                        "{} ({remote_ts})",
                                                        t!("window.settings.sync.conflict_remote")
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(text_muted()))
                                                    .child(format_summary_line(
                                                        &conflict.remote_summary,
                                                    )),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Button::action(
                                            "settings-sync-resolve-merge",
                                            t!("window.settings.sync.resolve_merge").to_string(),
                                        )
                                        .primary()
                                        .disabled(busy)
                                        .on_click({
                                            let h = handle.clone();
                                            move |_, _, cx| {
                                                h.update(cx, |this, cx| {
                                                    this.trigger_sync_action(
                                                        SyncAction::Resolve(
                                                            ResolveStrategy::SmartMerge,
                                                        ),
                                                        cx,
                                                    );
                                                });
                                            }
                                        }),
                                    )
                                    .child(
                                        Button::action(
                                            "settings-sync-resolve-remote",
                                            t!("window.settings.sync.resolve_remote").to_string(),
                                        )
                                        .disabled(busy)
                                        .on_click({
                                            let h = handle.clone();
                                            move |_, _, cx| {
                                                h.update(cx, |this, cx| {
                                                    this.trigger_sync_action(
                                                        SyncAction::Resolve(
                                                            ResolveStrategy::UseRemote,
                                                        ),
                                                        cx,
                                                    );
                                                });
                                            }
                                        }),
                                    )
                                    .child(
                                        Button::action(
                                            "settings-sync-resolve-local",
                                            t!("window.settings.sync.resolve_local").to_string(),
                                        )
                                        .disabled(busy)
                                        .on_click({
                                            let h = handle.clone();
                                            move |_, _, cx| {
                                                h.update(cx, |this, cx| {
                                                    this.trigger_sync_action(
                                                        SyncAction::Resolve(
                                                            ResolveStrategy::UseLocal,
                                                        ),
                                                        cx,
                                                    );
                                                });
                                            }
                                        }),
                                    )
                                    .child(
                                        Button::action(
                                            "settings-sync-resolve-cancel",
                                            t!("window.settings.sync.cancel").to_string(),
                                        )
                                        .ghost()
                                        .disabled(busy)
                                        .on_click({
                                            let h = handle.clone();
                                            move |_, _, cx| {
                                                h.update(cx, |this, cx| {
                                                    this.sync_state.pending_conflict = None;
                                                    cx.notify();
                                                });
                                            }
                                        }),
                                    ),
                            ),
                    )
                })
                // --- S3 Configuration ---
                .child(
                    Section::new()
                        .header(t!("window.settings.sync.section_s3"))
                        .desc(t!("window.settings.sync.section_s3_desc"))
                        .field(
                            t!("window.settings.sync.enabled").to_string(),
                            Switch::new("settings-sync-enabled")
                                .checked(cfg.enabled)
                                .on_change({
                                    let h = handle.clone();
                                    move |checked, _, cx| {
                                        let _ = config::update(|c| c.sync.enabled = *checked);
                                        h.update(cx, |_, cx| cx.notify());
                                    }
                                }),
                        )
                        .field(
                            t!("window.settings.sync.auto_startup").to_string(),
                            Switch::new("settings-sync-auto-startup")
                                .checked(cfg.auto_sync_on_startup)
                                .on_change({
                                    let h = handle.clone();
                                    move |checked, _, cx| {
                                        let _ = config::update(|c| {
                                            c.sync.auto_sync_on_startup = *checked;
                                        });
                                        h.update(cx, |_, cx| cx.notify());
                                    }
                                }),
                        )
                        .field(
                            t!("window.settings.sync.endpoint").to_string(),
                            div().w(px(260.0)).child(StyledInput::new(
                                "settings-sync-endpoint",
                                self.sync_state.endpoint_input.clone(),
                            )),
                        )
                        .field(
                            t!("window.settings.sync.region").to_string(),
                            div().w(px(260.0)).child(StyledInput::new(
                                "settings-sync-region",
                                self.sync_state.region_input.clone(),
                            )),
                        )
                        .field(
                            t!("window.settings.sync.bucket").to_string(),
                            div().w(px(260.0)).child(StyledInput::new(
                                "settings-sync-bucket",
                                self.sync_state.bucket_input.clone(),
                            )),
                        )
                        .field(
                            t!("window.settings.sync.object_key").to_string(),
                            div().w(px(260.0)).child(StyledInput::new(
                                "settings-sync-object-key",
                                self.sync_state.object_key_input.clone(),
                            )),
                        )
                        .field(
                            t!("window.settings.sync.path_style").to_string(),
                            Switch::new("settings-sync-path-style")
                                .checked(cfg.path_style)
                                .on_change({
                                    let h = handle.clone();
                                    move |checked, _, cx| {
                                        let _ = config::update(|c| c.sync.path_style = *checked);
                                        h.update(cx, |_, cx| cx.notify());
                                    }
                                }),
                        )
                        .field(
                            t!("window.settings.sync.access_key").to_string(),
                            div().w(px(260.0)).child(StyledInput::new(
                                "settings-sync-access-key",
                                self.sync_state.access_key_input.clone(),
                            )),
                        )
                        .field(
                            t!("window.settings.sync.secret_key").to_string(),
                            div().w(px(260.0)).child(StyledInput::new(
                                "settings-sync-secret-key",
                                self.sync_state.secret_key_input.clone(),
                            )),
                        )
                        .field(
                            t!("window.settings.sync.passphrase").to_string(),
                            div().w(px(260.0)).child(StyledInput::new(
                                "settings-sync-passphrase",
                                self.sync_state.passphrase_input.clone(),
                            )),
                        ),
                ),
        )
    }
}
