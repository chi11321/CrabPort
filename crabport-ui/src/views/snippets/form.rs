//! Snippet form dialog (create / edit).
//!
//! Mirrors the overlay-dialog pattern used by `TunnelFormState` /
//! `TunnelFormView` in `crabport-ui/src/views/tunnels/form.rs`:
//! - `SnippetFormState` is owned by `CrabportApp` and holds `Entity<InputState>`
//!   fields plus open/close animation state.
//! - `SnippetFormView` is a pure `RenderOnce` renderer that reads a snapshot of
//!   the state and emits an absolute overlay + centered dialog.
//!
//! The view does NOT persist anything itself — it reads its inputs, packages
//! them into a `SnippetFormOutput`, and invokes the `on_save` callback. The
//! caller (`CrabportApp`) is responsible for store CRUD.

use std::rc::Rc;

use gpui::*;
use gpui_component::input::{InputState, TextareaState};
use rust_i18n::t;

use crabport_core::credential::{GroupEntry, GroupKind};

use crate::app::CrabportApp;
use crate::app_state::AppState;
use crate::components::form::{
    form_footer, form_title, group_dropdown, label_block, pop_form_dialog, text_field,
};
use crate::components::overlay::render_pop_overlay;
use crate::components::scroll::{ScrollView, ScrollbarMode};

// ---------------------------------------------------------------------------
// Output passed to the save callback
// ---------------------------------------------------------------------------

/// Parsed form values handed to the `on_save` callback. The caller resolves
/// `editing_id` against the store (UPDATE if `Some`, INSERT if `None`).
#[derive(Clone, Debug)]
pub struct SnippetFormOutput {
    pub editing_id: Option<i64>,
    pub name: String,
    pub command: String,
    /// Starred by the user to pin it above un-starred snippets.
    pub favorite: bool,
    /// FK into the `groups` table. `None` = ungrouped.
    pub group_id: Option<i64>,
}

// ---------------------------------------------------------------------------
// SnippetValidationErrors — per-field error strings shown via StyledInput.error()
// ---------------------------------------------------------------------------

/// Per-field validation errors for the snippet form. A field is `Some` when it
/// has an error to display; `None` means it passed validation.
#[derive(Clone, Default)]
pub struct SnippetValidationErrors {
    pub name: Option<SharedString>,
    pub command: Option<SharedString>,
}

impl SnippetValidationErrors {
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.command.is_none()
    }
}

// ---------------------------------------------------------------------------
// SnippetFormState — owned by CrabportApp
// ---------------------------------------------------------------------------

/// Holds all mutable state for the snippet form overlay so that
/// `SnippetFormView` can be a pure `RenderOnce` renderer.
#[derive(Clone)]
pub struct SnippetFormState {
    /// `Some(id)` when editing an existing snippet; `None` when creating.
    pub editing_id: Option<i64>,
    pub name_input: Entity<InputState>,
    /// Created with `.multi_line(true)` so the underlying InputState is a
    /// textarea. The `StyledInput` also receives `.multi_line(true).rows(5)`
    /// at render time to size the shell.
    pub command_input: Entity<TextareaState>,
    /// Open/close animation state. `true` while the overlay is visible
    /// (drives the backdrop fade + dialog slide-in transition).
    pub open: bool,
    /// Per-field validation errors. Populated by `validate()` and rendered
    /// via `StyledInput.error(...)` on the relevant fields. Cleared on open.
    pub errors: SnippetValidationErrors,
    /// Starred flag, edited via a star toggle in the form.
    pub favorite: bool,
    /// FK into the `groups` table. `None` = ungrouped. Edited via a group
    /// dropdown in the form.
    pub group_id: Option<i64>,
    /// Open state for the group dropdown. Owned here so the renderer is a
    /// pure function of the state (mirrors `host_dropdown_open` on the tunnel
    /// form).
    pub group_dropdown_open: bool,
    /// Search input for the group dropdown (filtering + create).
    pub group_search_input: Entity<InputState>,
    pub on_close: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
    pub on_save: Option<Rc<dyn Fn(SnippetFormOutput, &mut Window, &mut App) + 'static>>,
}

impl SnippetFormState {
    pub fn new(window: &mut Window, cx: &mut App) -> Self {
        let name_input = cx.new(|cx| InputState::new(window, cx));
        let command_input = cx.new(|cx| TextareaState::new(window, cx));
        let group_search_input = cx.new(|cx| InputState::new(window, cx));

        Self {
            editing_id: None,
            name_input,
            command_input,
            open: false,
            errors: SnippetValidationErrors::default(),
            favorite: false,
            group_id: None,
            group_dropdown_open: false,
            group_search_input,
            on_close: None,
            on_save: None,
        }
    }

    pub fn open(&mut self, window: &mut Window, cx: &mut App) {
        self.open = true;
        self.errors = SnippetValidationErrors::default();
        self.name_input.update(cx, |state, cx| {
            state.focus(window, cx);
        });
    }

    pub fn close(&mut self) {
        self.open = false;
        self.group_dropdown_open = false;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Reset all fields to blank defaults and open the dialog in create mode.
    pub fn open_for_create(&mut self, window: &mut Window, cx: &mut App) {
        self.editing_id = None;
        self.favorite = false;
        self.group_id = None;
        self.group_dropdown_open = false;
        self.group_search_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.name_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.command_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.open(window, cx);
    }

    /// Populate the fields from an existing snippet, set `editing_id`,
    /// and open the dialog in edit mode.
    pub fn open_for_edit(
        &mut self,
        id: i64,
        name: &str,
        command: &str,
        favorite: bool,
        group_id: Option<i64>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let name = name.to_string();
        let command = command.to_string();
        self.editing_id = Some(id);
        self.favorite = favorite;
        self.group_id = group_id;
        self.group_dropdown_open = false;
        self.group_search_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.name_input
            .update(cx, |state, cx| state.set_value(&name, window, cx));
        self.command_input
            .update(cx, |state, cx| state.set_value(&command, window, cx));
        self.open(window, cx);
    }

    pub fn name_text(&self, cx: &App) -> String {
        self.name_input.read(cx).text().to_string()
    }

    pub fn command_text(&self, cx: &App) -> String {
        self.command_input.read(cx).text().to_string()
    }

    /// Build a `SnippetFormOutput` from the current form state.
    pub fn output(&self, cx: &App) -> SnippetFormOutput {
        SnippetFormOutput {
            editing_id: self.editing_id,
            name: self.name_text(cx),
            command: self.command_text(cx),
            favorite: self.favorite,
            group_id: self.group_id,
        }
    }

    /// Validate the form against the required-field rules. Populates
    /// `self.errors` and returns `true` if the form is valid (no errors).
    ///
    /// Rules:
    /// - Name is required (non-empty after trim).
    /// - Command is required (non-empty after trim).
    pub fn validate(&mut self, cx: &App) -> bool {
        let mut errors = SnippetValidationErrors::default();

        if self.name_text(cx).trim().is_empty() {
            errors.name = Some(t!("snippets.error_name_required").into());
        }

        if self.command_text(cx).trim().is_empty() {
            errors.command = Some(t!("snippets.error_command_required").into());
        }

        let ok = errors.is_empty();
        self.errors = errors;
        ok
    }
}

// ---------------------------------------------------------------------------
// SnippetFormView — pure RenderOnce renderer
// ---------------------------------------------------------------------------

#[derive(IntoElement)]
pub struct SnippetFormView {
    open: bool,
    editing: bool,
    name_input: Entity<InputState>,
    command_input: Entity<TextareaState>,
    errors: SnippetValidationErrors,
    group_id: Option<i64>,
    group_dropdown_open: bool,
    group_search_input: Entity<InputState>,
    app: Entity<CrabportApp>,
    on_close: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
    on_save: Option<Rc<dyn Fn(SnippetFormOutput, &mut Window, &mut App) + 'static>>,
}

impl SnippetFormView {
    pub fn new(state: &SnippetFormState, app: Entity<CrabportApp>) -> Self {
        Self {
            open: state.open,
            editing: state.editing_id.is_some(),
            name_input: state.name_input.clone(),
            command_input: state.command_input.clone(),
            errors: state.errors.clone(),
            group_id: state.group_id,
            group_dropdown_open: state.group_dropdown_open,
            group_search_input: state.group_search_input.clone(),
            app,
            on_close: state.on_close.clone(),
            on_save: state.on_save.clone(),
        }
    }
}

impl RenderOnce for SnippetFormView {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // Load snippet groups from the store so newly-created groups appear
        // without a round-trip through the app state (mirrors how the tunnel
        // form receives `hosts` pre-loaded).
        let groups = AppState::store(cx)
            .lock()
            .groups(GroupKind::Snippet)
            .unwrap_or_default();

        let open = self.open;
        let on_close = self.on_close.clone();
        render_pop_overlay(
            ElementId::Name("snippet-edit-overlay".into()),
            open,
            on_close,
            window,
            cx,
            |container_bounds, _cx| render_dialog(self, groups, container_bounds),
        )
    }
}

// ---------------------------------------------------------------------------
// Render helpers
// ---------------------------------------------------------------------------

fn render_dialog(
    view: SnippetFormView,
    groups: Vec<GroupEntry>,
    container_bounds: Bounds<Pixels>,
) -> impl IntoElement {
    let SnippetFormView {
        open,
        editing,
        name_input,
        command_input,
        errors,
        group_id,
        group_dropdown_open,
        group_search_input,
        app,
        on_close,
        on_save,
    } = view;

    let title = if editing {
        t!("snippets.edit_title").to_string()
    } else {
        t!("snippets.new_button").to_string()
    };

    pop_form_dialog(
        "snippet-edit-dialog",
        open,
        container_bounds,
        size(px(420.0), px(520.0)),
        |d| d,
    )
    // Fixed header: Title + Name + Group
    .child(
        div()
            .flex_shrink_0()
            .p_6()
            .pb_0()
            .flex()
            .flex_col()
            .gap_4()
            .child(form_title(title))
            .child(text_field(
                "snippet-edit-name",
                name_input,
                t!("snippets.name").to_string(),
                errors.name.clone(),
            ))
            .child(render_group_selector(
                group_id,
                group_dropdown_open,
                groups,
                group_search_input,
                app.clone(),
            )),
    )
    // Scrollable body below Group: Command (multi-line)
    .child(
        ScrollView::new("snippet-form-scroll")
            .flex_1()
            .min_h_0()
            .mode(ScrollbarMode::Always)
            .content_style(|d| d.px_6().pb_4().flex().flex_col().gap_4())
            .child(
                text_field(
                    "snippet-edit-command",
                    command_input,
                    t!("snippets.command").to_string(),
                    errors.command.clone(),
                )
                .multi_line(true)
                .rows(5),
            ),
    )
    // Fixed footer: Buttons
    .child(
        div()
            .flex_shrink_0()
            .p_6()
            .pt_2()
            .child(render_buttons(app, on_close, on_save)),
    )
}

fn render_buttons(
    app: Entity<CrabportApp>,
    on_close: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
    on_save: Option<Rc<dyn Fn(SnippetFormOutput, &mut Window, &mut App) + 'static>>,
) -> impl IntoElement {
    let overlay_id = ElementId::Name("snippet-edit-overlay".into());
    let dialog_id = ElementId::Name("snippet-edit-dialog".into());

    form_footer(
        "snippet-edit-cancel",
        t!("snippets.cancel").to_string(),
        on_close,
        "snippet-edit-save",
        t!("snippets.save").to_string(),
        move |_e, w, cx| {
            // Reset the overlay/dialog transitions so the next open
            // starts fresh (mirrors tunnel form's save button).
            gpui_animation::reset_transition(&overlay_id);
            gpui_animation::reset_transition(&dialog_id);
            // Validate required fields before building the output. If
            // invalid, per-field errors are shown and the save flow is
            // aborted (no toast — per-field errors are sufficient).
            let output: Option<SnippetFormOutput> = app.update(cx, |app, cx| {
                let valid = app
                    .snippet_form
                    .as_mut()
                    .map(|form| form.validate(cx))
                    .unwrap_or(true);
                if !valid {
                    cx.notify();
                    return None;
                }
                app.snippet_form.as_ref().map(|form| form.output(cx))
            });
            if let Some(out) = output {
                if let Some(ref cb) = on_save {
                    cb(out, w, cx);
                }
            }
        },
    )
}

// ---------------------------------------------------------------------------
// Group dropdown
// ---------------------------------------------------------------------------

/// Group dropdown. Items = `[tunnel_form.group_none] ++ groups`. Mirrors
/// `render_host_selector` in the tunnel form. Reuses the `tunnel_form.*`
/// i18n keys and an empty-string "None" sentinel (both preserved as-is).
fn render_group_selector(
    group_id: Option<i64>,
    dropdown_open: bool,
    groups: Vec<GroupEntry>,
    group_search_input: Entity<InputState>,
    app: Entity<CrabportApp>,
) -> impl IntoElement {
    label_block(t!("tunnel_form.group").to_string()).child(group_dropdown(
        "snippet-group-dropdown",
        t!("tunnel_form.group").to_string(),
        t!("tunnel_form.group_none").to_string(),
        "",
        GroupKind::Snippet,
        group_id,
        dropdown_open,
        group_search_input,
        groups,
        app,
        |app| {
            app.snippet_form
                .as_mut()
                .map(|f| (&mut f.group_id, &mut f.group_dropdown_open))
        },
    ))
}
