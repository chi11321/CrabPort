//! Snippets management view — the full-page sidebar view for managing saved
//! command snippets.
//!
//! Listed when the sidebar's "Snippets" item is active. Reads/writes the
//! same `snippets` Store table as the panel-tab Snippets view
//! ([`crate::views::panel::snippets_panel`]); the two are intentionally
//! distinct — the panel is a quick-run overlay next to the terminal, this
//! is the management surface (edit / delete).
//!
//! Layout mirrors [`crate::views::sessions::SessionsView`]:
//!
//! ```text
//! ┌─────────────────────────────────┐
//! │ Snippets              [+ New]   │
//! │ ─────────────────────────────── │
//! │ snippet_name                    │  ← right-click: Edit / Delete
//! │   command text (muted)          │
//! │ ...                             │
//! └─────────────────────────────────┘
//! ```

use std::collections::HashSet;
use std::rc::Rc;

use gpui::*;
use crabport_core::t;

use crabport_core::credential::GroupKind;

use crate::app::CrabportApp;
use crate::color::*;
use crate::components::card_grid::CardDragVisual;
use crate::components::context_menu::{
    ContextMenuController, ContextMenuItem, ContextMenuState, confirm_delete_item,
};
use crate::components::dialog::AlertController;
use crate::components::list_row::{
    card_action_button, favorite_star, interactive_card, mono_font,
};
use crate::motion::{RADIUS_MD, RADIUS_SM};
use crate::views::collection::{GroupedListView, render_grouped_list};
use crate::views::group_rename::{GroupRenameState, GroupRenameView};

// ---------------------------------------------------------------------------
// Submodules & re-exports
// ---------------------------------------------------------------------------

pub mod form;
pub use form::{SnippetFormOutput, SnippetFormState, SnippetFormView};

/// Color accent for the snippet kind badge. Uses `term_cyan()` so the
/// Snippets view reads visually distinct from Sessions (blue/magenta/
/// yellow) and Tunnels (blue/magenta/yellow) — all three grouped-list
/// views share the same badge shape but a different palette slot.
fn snippet_badge_color() -> u32 {
    term_cyan()
}

/// A snippet row shown in the management list.
#[derive(Clone)]
pub struct SnippetRow {
    pub id: i64,
    pub name: String,
    pub command: String,
    /// Starred by the user to pin it above un-starred snippets.
    pub favorite: bool,
    /// FK into the `groups` table. `None` = ungrouped.
    pub group_id: Option<i64>,
}

/// Snippets management view.
pub struct SnippetsView {
    /// The snippet row currently being hovered, if any. Keyed by
    /// `(id, is_favorite_copy)` so the favorites copy of an item and its
    /// real-group copy don't share hover state (they'd otherwise
    /// cross-highlight because both match the same id).
    hovered_snippet_id: Option<(i64, bool)>,
    /// The snippet row that triggered the currently-open context menu.
    context_menu_snippet_id: Option<(i64, bool)>,
    /// Snippet list, most-recently-created first. Reloaded from the Store
    /// before each render via `set_state`.
    snippets: Vec<SnippetRow>,
    /// Owning `CrabportApp` entity (weak to avoid a reference cycle with `AppCtx`).
    app: WeakEntity<CrabportApp>,
    /// Global context menu host (right-click Edit / Delete).
    context_menu: Option<Entity<ContextMenuController>>,
    /// Global alert dialog host (delete confirmation).
    alert_controller: Option<Entity<AlertController>>,
    /// "New" button callback — routes to `CrabportApp::open_snippet_form_for_create`.
    on_new: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
    /// "Edit" context-menu callback — routes to
    /// `CrabportApp::open_snippet_form_for_edit`. Receives the snippet id.
    on_edit: Option<Rc<dyn Fn(i64, &mut Window, &mut App)>>,
    /// Snippet form dialog state, pushed in before each render. When
    /// `Some`, `SnippetFormView` is rendered on top of the list.
    form_state: Option<SnippetFormState>,
    /// Per-group collapse state for the grouped list. A group id present in
    /// this set renders its header with a right-chevron and hides its rows.
    collapsed_groups: HashSet<i64>,
    /// Shared inline group-rename state (id + InputState).
    group_rename: GroupRenameState,
}

impl SnippetsView {
    pub fn new(app: WeakEntity<CrabportApp>) -> Self {
        Self {
            hovered_snippet_id: None,
            context_menu_snippet_id: None,
            snippets: Vec::new(),
            app,
            context_menu: None,
            alert_controller: None,
            on_new: None,
            on_edit: None,
            form_state: None,
            collapsed_groups: HashSet::new(),
            group_rename: GroupRenameState::new(),
        }
    }

    /// Push the latest external state into the view before render.
    /// `snippets` is re-read from the Store by the caller (`render_content`).
    #[allow(clippy::too_many_arguments)]
    pub fn set_state(
        &mut self,
        snippets: Vec<SnippetRow>,
        context_menu: Entity<ContextMenuController>,
        alert_controller: Entity<AlertController>,
        on_new: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
        on_edit: Option<Rc<dyn Fn(i64, &mut Window, &mut App)>>,
        form_state: Option<SnippetFormState>,
        cx: &mut Context<Self>,
    ) {
        // Clear stale hover if the snippet disappeared.
        if let Some((id, _)) = self.hovered_snippet_id
            && !snippets.iter().any(|s| s.id == id)
        {
            self.hovered_snippet_id = None;
        }
        self.snippets = snippets;
        self.context_menu = Some(context_menu);
        self.alert_controller = Some(alert_controller);
        self.on_new = on_new;
        self.on_edit = on_edit;
        self.form_state = form_state;
        let _ = cx;
    }

    /// Delete a snippet by id (after confirmation).
    fn delete_snippet(&mut self, id: i64, cx: &mut Context<Self>) {
        let store = crate::app_state::AppState::store(cx);
        let _ = store.lock().remove_snippet(id);
        crate::app_state::AppState::invalidate_snippets(cx);
        cx.notify();
    }
}

impl GroupRenameView for SnippetsView {
    fn group_rename(&mut self) -> &mut GroupRenameState {
        &mut self.group_rename
    }

    fn app_entity(&self) -> Option<Entity<CrabportApp>> {
        self.app.upgrade()
    }
}

impl GroupedListView for SnippetsView {
    type Item = SnippetRow;

    const ID_PREFIX: &'static str = "snippet";
    const MENU_NS: &'static str = "snippets";
    const GROUP_KIND: GroupKind = GroupKind::Snippet;
    const ROW_HEIGHT: f32 = 62.0;
    const CARD_MIN_WIDTH: f32 = 240.0;
    const CARD_MAX_WIDTH: f32 = 360.0;
    const SKIP_EMPTY_GROUPS: bool = true;
    const WRAP_SECTIONS: bool = false;
    const TITLE_KEY: &'static str = "sidebar.snippets";
    const NEW_BUTTON_ID: &'static str = "snippets-new-btn";
    const NEW_BUTTON_KEY: &'static str = "snippets.new_button";
    const EMPTY_KEY: &'static str = "snippets.empty";
    const FORM_DIALOG_ID: &'static str = "snippet-edit-dialog";

    fn items(&self) -> &[SnippetRow] {
        &self.snippets
    }
    fn item_id(item: &SnippetRow) -> i64 {
        item.id
    }
    fn item_group_id(item: &SnippetRow) -> Option<i64> {
        item.group_id
    }
    fn item_favorite(item: &SnippetRow) -> bool {
        item.favorite
    }
    fn cmp_ungrouped(a: &SnippetRow, b: &SnippetRow) -> std::cmp::Ordering {
        b.id.cmp(&a.id)
    }

    fn context_menu_handle(&self) -> Option<Entity<ContextMenuController>> {
        self.context_menu.clone()
    }
    fn alert_handle(&self) -> Option<Entity<AlertController>> {
        self.alert_controller.clone()
    }
    fn on_new_cb(&self) -> Option<Rc<dyn Fn(&mut Window, &mut App)>> {
        self.on_new.clone()
    }

    fn hover_state(&self) -> Option<(i64, bool)> {
        self.hovered_snippet_id
    }
    fn menu_row_state(&mut self) -> &mut Option<(i64, bool)> {
        &mut self.context_menu_snippet_id
    }
    fn collapsed_groups(&mut self) -> &mut HashSet<i64> {
        &mut self.collapsed_groups
    }

    fn render_row(
        &self,
        snippet: &SnippetRow,
        is_favorite_copy: bool,
        is_hovered: bool,
        force_highlight: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(app) = self.app.upgrade() else {
            return div().into_any_element();
        };
        snippet_row(
            snippet,
            is_favorite_copy,
            is_hovered,
            force_highlight,
            cx.entity().downgrade(),
            self.context_menu.clone(),
            self.alert_controller.clone(),
            self.on_edit.clone(),
            app,
        )
        .into_any_element()
    }

    fn drag_visual(&self, snippet: &SnippetRow) -> CardDragVisual {
        let title = if snippet.name.is_empty() {
            snippet.command.clone()
        } else {
            snippet.name.clone()
        };
        CardDragVisual {
            title: title.into(),
            subtitle: None,
            mono_line: snippet.command.clone().into(),
            footer_line: None,
            icon: "icons/braces.svg",
            accent_color: snippet_badge_color(),
            status_badge: None,
        }
    }

    fn set_item_group(
        app: &mut CrabportApp,
        item_id: i64,
        group_id: Option<i64>,
        cx: &mut Context<CrabportApp>,
    ) {
        app.set_snippet_group(item_id, group_id, cx);
    }

    fn toggle_item_favorite(app: &mut CrabportApp, item_id: i64, cx: &mut Context<CrabportApp>) {
        app.toggle_snippet_favorite(item_id, cx);
    }

    fn render_overlay(&self, _cx: &mut Context<Self>) -> Option<AnyElement> {
        let app = self.app.upgrade()?;
        self.form_state
            .as_ref()
            .map(|state| SnippetFormView::new(state, app).into_any_element())
    }
}

impl Render for SnippetsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        render_grouped_list(self, cx)
    }
}

// ---------------------------------------------------------------------------
// Snippet row
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn snippet_row(
    snippet: &SnippetRow,
    is_favorite_copy: bool,
    is_hovered: bool,
    force_highlight: bool,
    entity: WeakEntity<SnippetsView>,
    context_menu: Option<Entity<ContextMenuController>>,
    alert_controller: Option<Entity<AlertController>>,
    on_edit: Option<Rc<dyn Fn(i64, &mut Window, &mut App)>>,
    app: Entity<CrabportApp>,
) -> impl IntoElement {
    // The favorites bucket renders the same snippet a second time (the
    // item also appears under its real group below). Each instance needs
    // a distinct transition id, otherwise hover state is shared across
    // both and they animate in lockstep. Suffix "-fav" disambiguates the
    // copy.
    let row_id = ElementId::Name(
        format!(
            "snippet-row-{}{}",
            snippet.id,
            if is_favorite_copy { "-fav" } else { "" }
        )
        .into(),
    );

    let snippet_id = snippet.id;
    let snippet_name = snippet.name.clone();
    let snippet_command = snippet.command.clone();
    let is_favorite = snippet.favorite;
    let is_highlighted = is_hovered || force_highlight;

    let badge_color = snippet_badge_color();
    let star = favorite_star(
        "snippet",
        snippet_id,
        is_favorite_copy,
        is_favorite,
        is_highlighted || is_favorite,
        {
            let app = app.clone();
            move |cx| {
                app.update(cx, |app, cx| {
                    app.toggle_snippet_favorite(snippet_id, cx);
                });
            }
        },
    )
    .into_any_element();

    let edit_quick_btn = card_action_button(
        ElementId::Name(
            format!(
                "snippet-edit-{}{}",
                snippet_id,
                if is_favorite_copy { "-fav" } else { "" }
            )
            .into(),
        ),
        "icons/square-pen.svg",
        is_highlighted,
        term_blue(),
        Some("snippet-edit-dialog"),
        {
            let on_edit = on_edit.clone();
            move |w, cx| {
                if let Some(ref cb) = on_edit {
                    cb(snippet_id, w, cx);
                }
            }
        },
    )
    .into_any_element();

    let header_row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .w_full()
        .min_w_0()
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .size_7()
                .rounded(RADIUS_MD)
                .bg(rgba((badge_color << 8) | 0x16))
                .border_1()
                .border_color(rgba((badge_color << 8) | 0x30))
                .child(
                    svg()
                        .path("icons/braces.svg")
                        .size_3p5()
                        .text_color(rgb(badge_color)),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(text_primary()))
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(if snippet.name.is_empty() {
                    snippet_command.clone()
                } else {
                    snippet.name.clone()
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_0p5()
                .flex_shrink_0()
                .child(edit_quick_btn)
                .child(star),
        )
        .into_any_element();

    let command_row = div()
        .w_full()
        .px_2()
        .py_1()
        .rounded(RADIUS_SM)
        .bg(rgb(bg_base()))
        .border_1()
        .border_color(rgb(border()))
        .font_family(mono_font())
        .text_xs()
        .text_color(rgb(text_muted()))
        .whitespace_nowrap()
        .overflow_hidden()
        .text_ellipsis()
        .child(snippet_command.clone())
        .into_any_element();

    interactive_card(
        row_id,
        is_highlighted,
        badge_color,
        entity.clone(),
        (snippet_id, is_favorite_copy),
        |view| &mut view.hovered_snippet_id,
        // Right-click context menu: Favorite / Edit / Delete.
        move |el| {
            el.on_mouse_down(MouseButton::Right, {
                move |event, _w, cx| {
                    let Some(ref cm) = context_menu else {
                        return;
                    };
                    let _ = entity.update(cx, |view, cx| {
                        view.context_menu_snippet_id = Some((snippet_id, is_favorite_copy));
                        cx.notify();
                    });
                    let pos = event.position;
                    let entity_for_delete = entity.clone();
                    let alert_controller = alert_controller.clone();
                    let snippet_name = snippet_name.clone();
                    let on_edit = on_edit.clone();
                    let app = app.clone();
                    cm.update(cx, |c, cx| {
                        c.show(
                            ContextMenuState {
                                position: pos,
                                items: build_snippet_context_menu(
                                    snippet_id,
                                    is_favorite,
                                    pos,
                                    on_edit,
                                    entity_for_delete.clone(),
                                    alert_controller.clone(),
                                    snippet_name.clone(),
                                    app,
                                ),
                                ..ContextMenuState::default()
                            },
                            cx,
                        );
                    });
                }
            })
        },
        vec![header_row, command_row],
    )
}

/// Build the right-click context menu items for a snippet.
///
/// Order: Favorite toggle, Edit, Delete.
fn build_snippet_context_menu(
    snippet_id: i64,
    is_favorite: bool,
    menu_pos: Point<Pixels>,
    on_edit: Option<Rc<dyn Fn(i64, &mut Window, &mut App)>>,
    entity: WeakEntity<SnippetsView>,
    alert_controller: Option<Entity<AlertController>>,
    snippet_name: String,
    app: Entity<CrabportApp>,
) -> Vec<ContextMenuItem> {
    let mut items: Vec<ContextMenuItem> = Vec::new();

    // Favorite / Unfavorite toggle.
    let app_for_fav = app.clone();
    items.push(
        ContextMenuItem::new(
            if is_favorite {
                t!("snippets.unfavorite").to_string()
            } else {
                t!("snippets.favorite").to_string()
            },
            move |_w, cx| {
                app_for_fav.update(cx, |app, cx| {
                    app.toggle_snippet_favorite(snippet_id, cx);
                });
            },
        )
        .divider_after(),
    );

    // Edit
    items.push(ContextMenuItem::new(t!("snippets.edit").to_string(), {
        let on_edit = on_edit.clone();
        move |w, cx| {
            gpui_animation::preset::pop::record_pop_origin("snippet-edit-dialog", menu_pos);
            if let Some(ref cb) = on_edit {
                cb(snippet_id, w, cx);
            }
        }
    }));

    // Delete (with confirmation)
    items.push(confirm_delete_item(
        t!("snippets.delete").to_string(),
        alert_controller,
        {
            let snippet_name = snippet_name.clone();
            move || {
                (
                    t!("snippets.delete_title").to_string().into(),
                    Some(
                        t!("snippets.delete_prompt", name = snippet_name.as_str())
                            .to_string()
                            .into(),
                    ),
                    t!("snippets.delete_confirm").to_string().into(),
                )
            }
        },
        Rc::new(move |_w, cx| {
            let _ = entity.update(cx, |view, cx| {
                view.delete_snippet(snippet_id, cx);
            });
        }),
    ));

    items
}
