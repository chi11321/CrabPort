//! Declarative grouped settings-section card builder.
//!
//! Renders a cohesive macOS/Termius-style grouped settings block:
//!
//! ```text
//! Section Title
//! Optional muted description
//! ┌────────────────────────────────────────────────────────┐
//! │ Row Label                                  [ Control ] │
//! │ Optional row subtitle                                  │
//! ├────────────────────────────────────────────────────────┤
//! │ Another Label                              [ Control ] │
//! └────────────────────────────────────────────────────────┘
//! ```
//!
//! Every row shares consistent vertical padding (`py_3`), horizontal inset
//! (`px_4`), hairline separators, and clear left-label / right-control
//! alignment so controls never float awkwardly in empty space.

use gpui::prelude::FluentBuilder;
use gpui::*;

use crate::color::*;
use crate::motion::RADIUS_LG;

enum SectionRow {
    Field {
        label: SharedString,
        desc: Option<SharedString>,
        mono_desc: bool,
        control: AnyElement,
    },
    Bare {
        control: AnyElement,
    },
}

/// A grouped settings section: optional header + description above a bordered
/// surface card containing uniformly padded rows separated by hairlines.
#[derive(IntoElement)]
pub struct Section {
    header: Option<SharedString>,
    desc: Option<SharedString>,
    header_action: Option<AnyElement>,
    rows: Vec<SectionRow>,
}

impl Default for Section {
    fn default() -> Self {
        Self::new()
    }
}

impl Section {
    pub fn new() -> Self {
        Self {
            header: None,
            desc: None,
            header_action: None,
            rows: Vec::new(),
        }
    }

    /// Section heading shown above the card.
    pub fn header(mut self, text: impl Into<SharedString>) -> Self {
        self.header = Some(text.into());
        self
    }

    /// Muted section subtitle shown directly below the heading.
    pub fn desc(mut self, text: impl Into<SharedString>) -> Self {
        self.desc = Some(text.into());
        self
    }

    /// Optional trailing action button aligned on the right of the section header.
    pub fn header_action(mut self, action: impl IntoElement + 'static) -> Self {
        self.header_action = Some(action.into_any_element());
        self
    }

    /// Add a labelled row: `label` on the left, `control` anchored on the right.
    pub fn field(
        mut self,
        label: impl Into<SharedString>,
        control: impl IntoElement + 'static,
    ) -> Self {
        self.rows.push(SectionRow::Field {
            label: label.into(),
            desc: None,
            mono_desc: false,
            control: control.into_any_element(),
        });
        self
    }

    /// Add a labelled row with a muted subtitle under the label and `control`
    /// anchored on the right.
    pub fn field_with_desc(
        mut self,
        label: impl Into<SharedString>,
        desc: impl Into<SharedString>,
        control: impl IntoElement + 'static,
    ) -> Self {
        self.rows.push(SectionRow::Field {
            label: label.into(),
            desc: Some(desc.into()),
            mono_desc: false,
            control: control.into_any_element(),
        });
        self
    }

    /// Add a labelled row whose subtitle is rendered in a single-line truncated
    /// monospace font (ideal for file/directory paths).
    pub fn field_with_path(
        mut self,
        label: impl Into<SharedString>,
        path: impl Into<SharedString>,
        control: impl IntoElement + 'static,
    ) -> Self {
        self.rows.push(SectionRow::Field {
            label: label.into(),
            desc: Some(path.into()),
            mono_desc: true,
            control: control.into_any_element(),
        });
        self
    }

    /// Add a full-width custom row inside the card (e.g. a sub-page link row
    /// or keybind row that handles its own internal split layout).
    pub fn bare(mut self, control: impl IntoElement + 'static) -> Self {
        self.rows.push(SectionRow::Bare {
            control: control.into_any_element(),
        });
        self
    }
}

impl RenderOnce for Section {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let row_count = self.rows.len();
        let rows: Vec<AnyElement> = self
            .rows
            .into_iter()
            .enumerate()
            .map(|(ix, row)| {
                let row_el = match row {
                    SectionRow::Field {
                        label,
                        desc,
                        mono_desc,
                        control,
                    } => div()
                        .w_full()
                        .min_h(px(46.0))
                        .px_4()
                        .py_2p5()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .truncate()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(text_primary()))
                                        .child(label),
                                )
                                .when_some(desc, |el, desc| {
                                    el.child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(text_muted()))
                                            .when_else(
                                                mono_desc,
                                                |d| {
                                                    d.font_family(
                                                        crate::components::list_row::mono_font(),
                                                    )
                                                    .truncate()
                                                },
                                                |d| d.whitespace_normal(),
                                            )
                                            .child(desc),
                                    )
                                }),
                        )
                        .child(div().flex_shrink_0().child(control)),
                    SectionRow::Bare { control } => div()
                        .w_full()
                        .min_h(px(46.0))
                        .px_4()
                        .py_2p5()
                        .flex()
                        .flex_row()
                        .items_center()
                        .child(control),
                };

                let mut item = div().w_full().flex().flex_col().child(row_el);
                if ix + 1 < row_count {
                    item = item.child(
                        div()
                            .w_full()
                            .h_px()
                            .flex_shrink_0()
                            .bg(rgb(border())),
                    );
                }
                item.into_any_element()
            })
            .collect();

        let has_header_block =
            self.header.is_some() || self.desc.is_some() || self.header_action.is_some();

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .when(has_header_block, |el| {
                el.child(
                    div()
                        .w_full()
                        .px_0p5()
                        .flex()
                        .flex_row()
                        .items_end()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .when_some(self.header, |el, header| {
                                    el.child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(text_primary()))
                                            .child(header),
                                    )
                                })
                                .when_some(self.desc, |el, desc| {
                                    el.child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(text_muted()))
                                            .child(desc),
                                    )
                                }),
                        )
                        .when_some(self.header_action, |el, action| {
                            el.child(div().flex_shrink_0().child(action))
                        }),
                )
            })
            .when(!rows.is_empty(), |el| {
                el.child(
                    div()
                        .w_full()
                        .rounded(RADIUS_LG)
                        .bg(rgb(surface_hover()))
                        .border_1()
                        .border_color(rgb(border()))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .children(rows),
                )
            })
    }
}
