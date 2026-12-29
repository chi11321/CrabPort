use crate::color::*;
use crate::motion::{
    EASE_STANDARD, RADIUS_MD, RADIUS_XS, SPRING_TACTILE, duration_fast, duration_slow,
};
use gpui::{prelude::FluentBuilder, *};
use gpui_animation::animation::TransitionExt;
use gpui_animation::preset::pop::{PopOriginExt, PopTarget};
use std::rc::Rc;

// ---------------------------------------------------------------------------
// Button
// ---------------------------------------------------------------------------

/// Generates one `pub fn name(mut self, color: u32) -> Self` builder setter
/// per `name => field` pair.
macro_rules! color_setters {
    ( $( $name:ident => $field:ident ),+ $(,)? ) => {
        $( pub fn $name(mut self, color: u32) -> Self {
            self.$field = color;
            self
        } )+
    };
}

#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    style: StyleRefinement,
    children: Vec<AnyElement>,
    icon: Option<SharedString>,
    on_hover: Option<Rc<dyn Fn(&bool, &mut Window, &mut App) + 'static>>,
    on_click: Option<Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>>,
    on_close: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
    selected: Option<bool>,
    disabled: Option<bool>,
    centered: bool,
    /// When true, the content area allows text to wrap across multiple
    /// lines instead of being clamped to a single line with an ellipsis.
    /// Useful for buttons whose label is longer than the button width
    /// (e.g. the host-key confirmation buttons in the connection overlay).
    multiline: bool,
    // Colors
    bg: u32,
    bg_hover: u32,
    bg_selected: u32,
    bg_disabled: u32,
    border: u32,
    text_disabled: u32,
    /// Override for the icon's `text_color`. When `Some`, the svg uses this
    /// instead of the default selected/muted heuristic — used by `.primary()`
    /// so the icon stays light on a colored background.
    icon_color: Option<u32>,
    /// Whether to make the root div's hitbox block mouse interaction for
    /// elements behind it (without blocking scroll). See
    /// [`Self::occlude_mouse`].
    occlude_mouse: bool,
    /// Optional platform window-control area to register on the root div.
    /// See [`Self::window_control_area`].
    window_control: Option<gpui::WindowControlArea>,
    /// True when `.tab()` preset was applied: unselected labels render muted
    /// and smoothly brighten on hover or selection so active tabs stand out.
    is_tab: bool,
    /// Optional modal/popover target ID (+ optional resting destination
    /// override) so pressing this button records its click position via
    /// `gpui_animation::pop::PopOriginExt`.
    pop_origin_target: Option<(ElementId, Option<PopTarget>)>,
}

impl Styled for Button {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl ParentElement for Button {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl Button {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            style: Default::default(),
            children: Default::default(),
            icon: None,
            on_hover: None,
            on_click: None,
            on_close: None,
            selected: None,
            disabled: None,
            centered: false,
            multiline: false,
            bg: btn_bg(),
            bg_hover: btn_bg_hover(),
            bg_selected: btn_bg_selected(),
            bg_disabled: btn_bg_disabled(),
            border: btn_border(),
            text_disabled: btn_text_disabled(),
            icon_color: None,
            occlude_mouse: false,
            window_control: None,
            is_tab: false,
            pop_origin_target: None,
        }
    }

    /// The standard action button — the shape dialog and settings actions
    /// share: a minimum width (so a short label like “Remove” still reads as
    /// a button rather than a chip), inner horizontal padding so the label
    /// never touches the border, an auto-sized, centered label.
    ///
    /// ```ignore
    /// Button::action("settings-ai-add", t!("…").to_string()).on_click(…)
    /// ```
    pub fn action(id: impl Into<ElementId>, content: impl IntoElement + 'static) -> Self {
        Self::new(id)
            .child(content)
            .min_w(px(88.0))
            .px_3p5()
            .w_auto()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .centered(true)
    }

    // -- Color presets --

    pub fn tab(self) -> Self {
        Self {
            bg: tab_btn_bg(),
            bg_hover: tab_btn_bg_hover(),
            bg_selected: tab_btn_bg_selected(),
            bg_disabled: tab_btn_bg_disabled(),
            border: tab_btn_border(),
            text_disabled: tab_btn_text_disabled(),
            is_tab: true,
            ..self
        }
    }

    pub fn primary(self) -> Self {
        Self {
            bg: btn_primary_bg(),
            bg_hover: btn_primary_bg_hover(),
            bg_selected: btn_primary_bg_selected(),
            bg_disabled: btn_primary_bg_disabled(),
            border: btn_primary_border(),
            text_disabled: btn_primary_text_disabled(),
            // The primary button sits on a saturated accent fill, so the
            // icon must be light — same family as text_primary — regardless
            // of selection state. Without this, the default muted icon
            // disappears against the colored background.
            icon_color: Some(text_primary()),
            ..self
        }
    }

    /// Ghost button: transparent background, no visible border. Hover reveals
    /// a subtle surface background. Good for icon-only action buttons nested
    /// inside rows (edit / delete / etc.).
    pub fn ghost(mut self) -> Self {
        self.bg = btn_ghost_bg();
        self.bg_hover = btn_ghost_bg_hover();
        self.bg_selected = btn_ghost_bg_selected();
        self.bg_disabled = btn_ghost_bg_disabled();
        self.border = btn_ghost_border();
        self.text_disabled = btn_ghost_text_disabled();
        self
    }

    // -- Color overrides --

    color_setters!(
        bg => bg,
        bg_hover => bg_hover,
        bg_selected => bg_selected,
        bg_disabled => bg_disabled,
        border_color => border,
        text_disabled_color => text_disabled,
    );

    // -- Content & behavior --

    pub fn icon(mut self, path: impl Into<SharedString>) -> Self {
        self.icon = Some(path.into());
        self
    }

    /// Mark this button's hitbox as blocking the mouse for elements behind
    /// it (`HitboxBehavior::BlockMouse`, via [`InteractiveElement::occlude`]).
    /// Forwarded to the button's root `div` during render.
    ///
    /// Used by window-control buttons and `+` / sidebar-tab buttons so they
    /// win the hit-test over a `WindowControlArea::Drag` region registered on
    /// a parent or sibling container (see
    /// [`crate::layouts::tabbar::render_tab_bar`] and
    /// [`crate::components::window_layout::render_sidebar_window`]). In GPUI
    /// 0.3, `on_hit_test_window_control` checks the full `mouse_hit_test.ids`
    /// list (not just hovered hitboxes), so `block_mouse_except_scroll()`
    /// still allows a `Drag` hitbox behind the button to win `WM_NCHITTEST`
    /// (`HTCAPTION`) and swallow clicks on Windows. `occlude()` stops hit-test
    /// collection at this button so clicks and native `Min`/`Max`/`Close`
    /// hit-tests work reliably.
    pub fn occlude_mouse(mut self) -> Self {
        self.occlude_mouse = true;
        self
    }

    /// Register this button's hitbox as a platform window-control area so
    /// Windows' `WM_NCHITTEST` returns the matching `HT*BUTTON` code and the
    /// OS handles the NC interaction (correct hover highlight, double-click
    /// maximize, etc.). Forwarded to the button's root `div` during render.
    ///
    /// Only meaningful for the minimize / maximize / close buttons; the
    /// auxiliary About/Settings launcher buttons do not register a control
    /// area (they dispatch an app action via `on_click`).
    pub fn window_control_area(mut self, area: gpui::WindowControlArea) -> Self {
        self.window_control = Some(area);
        self
    }

    /// Override the icon's `text_color`. Use when a button sits on a
    /// colored background where the default muted icon would be unreadable
    /// (e.g. a primary button on a saturated accent fill).
    pub fn icon_color(mut self, color: u32) -> Self {
        self.icon_color = Some(color);
        self
    }

    /// Register this button as a click-origin launcher for any modal/popover
    /// keyed by `target_id` (`gpui_animation::pop::PopOriginExt`).
    pub fn pop_origin(mut self, target_id: impl Into<ElementId>) -> Self {
        self.pop_origin_target = Some((target_id.into(), None));
        self
    }

    /// Like [`Self::pop_origin`], but also specifies where the modal comes to
    /// rest when opened from this button (e.g. `PopTarget::Center` for a
    /// "+ New" button).
    pub fn pop_origin_to(mut self, target_id: impl Into<ElementId>, target: PopTarget) -> Self {
        self.pop_origin_target = Some((target_id.into(), Some(target)));
        self
    }

    pub fn on_hover(mut self, f: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_hover = Some(Rc::new(f));
        self
    }

    pub fn on_click(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Rc::new(f));
        self
    }

    pub fn on_close(mut self, f: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_close = Some(Rc::new(f));
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = Some(selected);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = Some(disabled);
        self
    }

    pub fn centered(mut self, centered: bool) -> Self {
        self.centered = centered;
        self
    }

    /// Allow the button's text content to wrap across multiple lines.
    ///
    /// By default the content area is `whitespace_nowrap` + `text_ellipsis`,
    /// so a long label is truncated to a single line. Enabling multiline
    /// swaps that for `whitespace_normal` and drops the ellipsis so the
    /// label wraps inside the button's width. Pair with an explicit height
    /// (e.g. `.h_10()`) tall enough to fit two lines.
    pub fn multiline(mut self, multiline: bool) -> Self {
        self.multiline = multiline;
        self
    }

    /// Clean up all gpui-animation state associated with this Button.
    /// Call this when the Button is removed from the render tree
    /// (e.g. when closing a tab) to prevent stale hover/transition state
    /// from persisting in the global DashMap.
    pub fn cleanup_animation(id: &ElementId, has_close: bool) {
        gpui_animation::reset_transition(id);
        if has_close {
            let close_bg_id = ElementId::Name(format!("{}-close-bg", id).into());
            let close_opacity_id = ElementId::Name(format!("{}-close-opacity", id).into());
            gpui_animation::reset_transition(&close_bg_id);
            gpui_animation::reset_transition(&close_opacity_id);
        }
    }
}

impl RenderOnce for Button {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let has_close = self.on_close.is_some();
        let is_selected = self.selected.unwrap_or_default();
        let is_tab = self.is_tab;

        // Track hover in GPUI keyed state when a close button is present so
        // hovering anywhere on the tab smoothly fades in the `×` close button.
        let hover_state = has_close.then(|| {
            let hover_key = ElementId::Name(format!("{}-hovered", self.id).into());
            window.use_keyed_state(hover_key, cx, |_, _| false)
        });
        let is_hovered = hover_state
            .as_ref()
            .map(|s| *s.read(cx))
            .unwrap_or(false);
        let view_id = window.current_view();

        // Move colors out of self so closures can capture by value
        let bg = self.bg;
        let bg_hover = self.bg_hover;
        let bg_selected = self.bg_selected;
        let bg_disabled = self.bg_disabled;
        let border = self.border;
        let text_disabled = self.text_disabled;
        let text_rest = if is_tab {
            text_muted()
        } else {
            text_primary()
        };
        let text_active = text_primary();
        // Interpret each color as rgba() so the alpha channel is respected.
        // Constants ≤ 0xFFFFFF (3-byte RGB) get an implicit opaque alpha
        // (0xff) appended; 4-byte 0xRRGGBBAA constants use their own alpha.
        let to_color = |c: u32| rgba(if c <= 0xFFFFFF { (c << 8) | 0xFF } else { c });

        let mut root = div()
            .id(self.id.clone())
            .flex()
            .items_center()
            .when_else(
                self.centered,
                |this| this.justify_center(),
                |this| this.justify_start(),
            )
            .w_full()
            .border_1()
            .border_color(to_color(border))
            .rounded(RADIUS_MD)
            .h_8()
            .overflow_hidden()
            .bg(to_color(bg))
            .when(!self.disabled.unwrap_or(false), |el| el.cursor_pointer())
            .when(self.occlude_mouse, |el| el.occlude())
            .when_some(self.window_control, |el, area| el.window_control_area(area))
            .when_some(self.pop_origin_target, |el, (id, target)| match target {
                Some(dest) => el.pop_origin_to(id, dest),
                None => el.pop_origin(id),
            });
        root.style().refine(&self.style);

        let multiline = self.multiline;
        // Icon color follows the selection/hover state so unselected tabs read
        // as muted and the active (or hovered) tab pops.
        let icon_color = self.icon_color.unwrap_or_else(|| {
            if is_selected || is_hovered {
                text_primary()
            } else {
                text_muted()
            }
        });

        // Icon
        let icon_el = self.icon.map(|path| {
            svg()
                .path(path)
                .size_4()
                .flex_shrink_0()
                .text_color(rgb(icon_color))
                .into_any_element()
        });

        // Content area
        let mut content = div()
            .items_center()
            .gap_2()
            .min_w_0()
            .overflow_hidden()
            .when_else(
                multiline,
                |this| {
                    // Multiline: use a column layout with full width so the
                    // text node is constrained to the button's content box
                    // and actually wraps. `whitespace_normal` only takes
                    // effect when the text element has a bounded width.
                    this.flex_col().w_full().whitespace_normal().text_center()
                },
                |this| this.flex().text_ellipsis().whitespace_nowrap(),
            );

        if has_close {
            content = content.flex_1();
        }

        if let Some(icon) = icon_el {
            content = content.child(icon);
        }

        let content = content.children(self.children);

        // Close area: smoothly fades & glides in when the tab is hovered
        // (or stays softly visible on the active tab so it's always reachable).
        let close_el = if has_close {
            let close_bg_id = ElementId::Name(format!("{}-close-bg", self.id).into());
            let close_opacity_id = ElementId::Name(format!("{}-close-opacity", self.id).into());
            let show_close = is_hovered || is_selected;
            let target_opacity = if is_hovered {
                1.0
            } else if is_selected {
                0.65
            } else {
                0.0
            };
            let rest_close_bg = rgba((btn_bg_hover() << 8) | 0x00);
            let hover_close_bg = rgba((btn_bg_hover() << 8) | 0xFF);

            Some(
                div()
                    .id(close_opacity_id.clone())
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_end()
                    .opacity(0.)
                    .child(
                        div()
                            .id(close_bg_id.clone())
                            .flex()
                            .items_center()
                            .justify_center()
                            .h_5()
                            .w_5()
                            .rounded(RADIUS_XS)
                            .bg(rest_close_bg)
                            .cursor_pointer()
                            .child(
                                svg()
                                    .path("icons/close.svg")
                                    .size_3p5()
                                    .text_color(rgb(text_primary())),
                            )
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click({
                                let on_close = self.on_close.clone();
                                move |_e, w, cx| {
                                    if let Some(ref cb) = on_close {
                                        cb(w, cx);
                                    }
                                    cx.stop_propagation();
                                }
                            })
                            .with_transition(close_bg_id)
                            .transition_on_hover(
                                duration_fast(),
                                EASE_STANDARD,
                                move |hovered, el| {
                                    if *hovered {
                                        el.bg(hover_close_bg)
                                    } else {
                                        el.bg(rest_close_bg)
                                    }
                                },
                            ),
                    )
                    .with_transition(close_opacity_id)
                    .transition_when_else(
                        show_close,
                        duration_fast(),
                        SPRING_TACTILE,
                        move |el| el.opacity(target_opacity),
                        |el| el.opacity(0.0),
                    )
                    .into_any_element(),
            )
        } else {
            None
        };

        let mut root = root.child(content);
        if let Some(close) = close_el {
            root = root.child(close);
        }

        // State transitions — use `move` closures so u32 values are captured by value ('static)
        let user_on_hover = self.on_hover;
        let has_hover_cb = user_on_hover.is_some() || hover_state.is_some();
        root.with_transition(self.id).when_else(
            self.disabled.unwrap_or_default(),
            move |this| {
                this.bg(to_color(bg_disabled))
                    .text_color(to_color(text_disabled))
            },
            move |this| {
                this.text_color(rgb(text_rest))
                    .when(has_hover_cb, |this| {
                        this.on_hover(move |h, w, cx| {
                            if let Some(ref state) = hover_state {
                                state.update(cx, |v, _| *v = *h);
                                cx.notify(view_id);
                            }
                            if let Some(ref on_hover) = user_on_hover {
                                (on_hover)(h, w, cx);
                            }
                        })
                    })
                    .when_some(self.on_click, |this, on_click| {
                        this.on_click(move |e, w, a| {
                            (on_click)(e, w, a);
                            // Prevent the click from bubbling to parent
                            // elements (e.g. row double-click handlers).
                            a.stop_propagation();
                        })
                    })
                    .transition_when_else(
                        is_selected,
                        duration_slow(),
                        EASE_STANDARD,
                        move |this| this.bg(to_color(bg_selected)).text_color(rgb(text_active)),
                        move |this| this.bg(to_color(bg)).text_color(rgb(text_rest)),
                    )
                    .transition_on_hover(duration_slow(), EASE_STANDARD, move |hovered, this| {
                        if *hovered {
                            this.bg(to_color(bg_hover)).text_color(rgb(text_active))
                        } else {
                            this
                        }
                    })
            },
        )
    }
}
