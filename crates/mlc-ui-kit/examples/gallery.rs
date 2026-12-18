//! Visual gallery of mlc-ui-kit components.
//! `cargo run -p mlc-ui-kit --example gallery`

use gpui::{
    App, Bounds, Context, Entity, FontWeight, SharedString, Window, WindowBounds, WindowOptions,
    anchored, deferred, div, prelude::*, px, size,
};
use gpui_platform::application;
use mlc_ui_kit::{
    Avatar, Badge, Button, ButtonSize, ButtonVariant, Checkbox, Chip, CodeBlock, Collapsible,
    Divider, DotStatus, Field, HighlightedLabel, IconButton, InputEvent, Kbd, Label, ListRow,
    Markdown, MarkdownDoc, Menu, Modal, SectionHeader, Select, SelectEvent, SelectOption, Spinner,
    StatusDot, Switch, TabItem, Tabs, TabsVariant, TextArea, TextInput, fuzzy_filter, icons,
};
use mlc_ui_theme::{ActiveTheme, Appearance};
use std::sync::Arc;

const SAMPLE_MD: &str = r#"# Markdown
Some **bold**, *italic*, ~~struck~~ and `inline code`, plus a [link](https://example.com).

- tight list item
- another with **style**
  1. nested ordered
  2. second
- [x] done task
- [ ] open task

> A quote with `code` inside.

```rust
fn main() {
    println!("hello from a fenced block");
}
```

A fence of 4 to 200 lines gets line numbers (and keeps its highlighting):

```crates/demo/src/lib.rs
/// Adds one.
pub fn inc(x: u32) -> u32 {
    x + 1 // never overflows here
}
```

```diff:src/lib.rs
@@ -1,2 +1,2 @@
-fn b() {}
+fn b() -> u8 { 1 }
```

| Tool | Calls |
|------|------:|
| bash | 12 |
| read_file | **40** |

---
The end."#;

const SAMPLE_DIFF: &str = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,3 +1,4 @@\n fn a() {}\n-fn b() {}\n+fn b() -> u8 { 1 }\n+fn c() {}\n";

const ROOMS: &[&str] = &[
    "malachite/#general",
    "malachite/#random",
    "malachite/forum/Fix the flaky test",
    "website/#design",
    "website/forum/Landing page copy",
    "infra/#deploys",
];

struct Gallery {
    single: Entity<TextInput>,
    masked: Entity<TextInput>,
    composer: Entity<TextArea>,
    filter: Entity<TextInput>,
    select: Entity<Select>,
    log: Vec<SharedString>,
    tab: usize,
    seg: usize,
    show_modal: bool,
    show_menu: bool,
    checked: bool,
    switch_on: bool,
    doc: Arc<MarkdownDoc>,
}

impl Gallery {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let single = cx.new(|cx| TextInput::single_line(cx).placeholder("Single-line input…"));
        let masked = cx.new(|cx| TextInput::single_line(cx).placeholder("API key").masked(true));
        let composer = cx.new(|cx| {
            TextArea::multi_line(cx)
                .placeholder("Message #general — Enter to send, Shift-Enter for newline")
                .rows(2, 8)
                .clear_on_submit(true)
        });
        let filter = cx.new(|cx| TextInput::single_line(cx).placeholder("Fuzzy filter rooms…"));
        let select = cx.new(|cx| {
            Select::new(
                vec![
                    SelectOption::new("gpt-5", "GPT-5").detail("OpenAI"),
                    SelectOption::new("grok-4", "Grok 4").detail("xAI"),
                    SelectOption::new("claude", "Claude Code").detail("Anthropic"),
                    SelectOption::simple("mock"),
                ],
                cx,
            )
            .selected_index(Some(0))
        });

        cx.subscribe(&composer, |this, _, ev: &InputEvent, cx| {
            if let InputEvent::Submit(text) = ev {
                this.log.push(format!("submitted: {text:?}").into());
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&single, |this, _, ev: &InputEvent, cx| {
            if let InputEvent::Submit(text) = ev {
                this.log.push(format!("single submit: {text:?}").into());
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&filter, |_, _, _: &InputEvent, cx| cx.notify()).detach();
        cx.subscribe(&select, |this, _, ev: &SelectEvent, cx| {
            let SelectEvent::Changed(ix, value) = ev;
            this.log.push(format!("select: {ix} {value}").into());
            cx.notify();
        })
        .detach();
        composer.update(cx, |c, cx| c.focus(window, cx));
        Self {
            single,
            masked,
            composer,
            filter,
            select,
            log: Vec::new(),
            tab: 0,
            seg: 1,
            show_modal: false,
            show_menu: false,
            checked: true,
            switch_on: false,
            doc: Arc::new(MarkdownDoc::parse(SAMPLE_MD)),
        }
    }

    fn section(title: &'static str, cx: &App) -> impl IntoElement {
        let t = cx.theme();
        div()
            .pt(px(18.))
            .pb(px(6.))
            .text_size(t.metrics.text_lg)
            .font_weight(FontWeight::SEMIBOLD)
            .child(title)
    }
}

impl Render for Gallery {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        let query = self.filter.read(cx).text().to_string();
        let matches = fuzzy_filter(&query, ROOMS, |s| s);

        div()
            .id("gallery-root")
            .size_full()
            .overflow_y_scroll()
            .bg(c.background)
            .text_color(c.text)
            // UI font plus the Phosphor fallback, so icons in plain text render too.
            .font(t.ui_font())
            .text_size(t.metrics.text_base)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .p(px(24.))
                    .max_w(px(920.))
                    // ── header
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_size(t.metrics.text_xl).font_weight(FontWeight::BOLD).child("mlc-ui-kit gallery"))
                            .child(
                                div()
                                    .flex()
                                    .gap(px(6.))
                                    .child(Button::subtle("dark", "Dark").size(ButtonSize::Sm).on_click(|_, _, cx| {
                                        mlc_ui_theme::set_appearance(Appearance::Dark, cx);
                                        cx.refresh_windows();
                                    }))
                                    .child(Button::subtle("light", "Light").size(ButtonSize::Sm).on_click(|_, _, cx| {
                                        mlc_ui_theme::set_appearance(Appearance::Light, cx);
                                        cx.refresh_windows();
                                    })),
                            ),
                    )
                    // ── buttons
                    .child(Self::section("Buttons", cx))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(Button::primary("b1", "New agent").icon(icons::PLUS).on_click(cx.listener(|this, _, _, cx| {
                                this.log.push("primary clicked".into());
                                cx.notify();
                            })))
                            .child(Button::ghost("b2", "Ghost"))
                            .child(Button::subtle("b3", "Subtle").icon_end(icons::CHEVRON_DOWN))
                            .child(Button::danger("b4", "Delete"))
                            .child(Button::new("b5", "Outline").variant(ButtonVariant::Outline))
                            .child(Button::primary("b6", "Disabled").disabled(true))
                            .child(Button::primary("b7", "Large").size(ButtonSize::Lg))
                            .child(Button::ghost("b8", "Tooltip").tooltip("Hello from a tooltip"))
                            .child(IconButton::new("i1", icons::GEAR).tooltip("Settings"))
                            .child(IconButton::new("i2", icons::CLOSE).variant(ButtonVariant::Subtle))
                            .child(IconButton::new("i3", icons::SEND).variant(ButtonVariant::Primary).tooltip("Send")),
                    )
                    // ── chips etc
                    .child(Self::section("Chips · Badges · Avatars · Status", cx))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(Chip::new("gpt-5").icon(icons::SPARK).icon_end(icons::CHEVRON_DOWN).on_click(|_, _, _| {}))
                            .child(Chip::new("Workspace write").color(c.warning))
                            .child(Chip::new("Selected").selected(true))
                            .child(Badge::count(3))
                            .child(Badge::count(140))
                            .child(Badge::new("NEW").color(c.success))
                            .child(Kbd::new("⌘K"))
                            .child(Avatar::new("claude code").status(Some(DotStatus::Busy)))
                            .child(Avatar::new("gpt-5").size(px(22.)))
                            .child(Avatar::new("you").glyph(icons::USER).size(px(32.)).status(Some(DotStatus::Online)))
                            .child(StatusDot::new(DotStatus::Idle))
                            .child(StatusDot::new(DotStatus::Busy).pulse(true))
                            .child(StatusDot::new(DotStatus::Waiting))
                            .child(StatusDot::new(DotStatus::Error))
                            .child(Spinner::new("spin").label("Thinking…")),
                    )
                    // ── inputs
                    .child(Self::section("Inputs", cx))
                    .child(Field::new("Name").hint("Enter emits Submit").child(self.single.clone()))
                    .child(Field::new("API key").required(true).child(self.masked.clone()))
                    .child(
                        Field::new("Composer").child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .p(px(10.))
                                .rounded(t.metrics.radius_lg)
                                .border_1()
                                .border_color(c.border_strong)
                                .bg(c.surface)
                                .child(self.composer.clone())
                                .child(
                                    div()
                                        .flex()
                                        .justify_between()
                                        .items_center()
                                        .child(Chip::new("Auto").icon(icons::LOCK))
                                        .child(IconButton::new("send", icons::SEND).variant(ButtonVariant::Primary)),
                                ),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .text_size(t.metrics.text_sm)
                            .text_color(c.text_muted)
                            .children(self.log.iter().rev().take(6).cloned()),
                    )
                    // ── form controls
                    .child(Self::section("Form controls", cx))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(16.))
                            .child(div().w(px(240.)).child(self.select.clone()))
                            .child(Checkbox::new("cb", self.checked).label("Auto-commit").on_change(cx.listener(
                                |this, v: &bool, _, cx| {
                                    this.checked = *v;
                                    cx.notify();
                                },
                            )))
                            .child(Switch::new("sw", self.switch_on).label("Full auto").on_change(cx.listener(
                                |this, v: &bool, _, cx| {
                                    this.switch_on = *v;
                                    cx.notify();
                                },
                            )))
                            .child(
                                div()
                                    .child(Button::subtle("menu-btn", "Menu").icon_end(icons::CHEVRON_DOWN).on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.show_menu = !this.show_menu;
                                            cx.notify();
                                        }),
                                    ))
                                    .when(self.show_menu, |d| {
                                        d.child(
                                            deferred(
                                                anchored().child(
                                                    div().mt(px(4.)).child(
                                                        Menu::new("demo-menu")
                                                            .header("Category")
                                                            .item("New channel", cx.listener(|this, _, _, cx| {
                                                                this.show_menu = false;
                                                                this.log.push("menu: new channel".into());
                                                                cx.notify();
                                                            }))
                                                            .item_with(Some(icons::FORUM.into()), "New forum", Some("⌘⇧N".into()), cx.listener(|this, _, _, cx| {
                                                                this.show_menu = false;
                                                                cx.notify();
                                                            }))
                                                            .separator()
                                                            .danger_item("Delete category", cx.listener(|this, _, _, cx| {
                                                                this.show_menu = false;
                                                                cx.notify();
                                                            }))
                                                            .on_dismiss(cx.listener(|this, _, _, cx| {
                                                                this.show_menu = false;
                                                                cx.notify();
                                                            })),
                                                    ),
                                                ),
                                            )
                                            .priority(5),
                                        )
                                    }),
                            )
                            .child(Button::primary("open-modal", "Open modal").on_click(cx.listener(|this, _, _, cx| {
                                this.show_modal = true;
                                cx.notify();
                            }))),
                    )
                    // ── tabs
                    .child(Self::section("Tabs", cx))
                    .child(
                        div()
                            .h(px(36.))
                            .border_b_1()
                            .border_color(c.border)
                            .child(
                                Tabs::new("tabs-u")
                                    .tab("Chat")
                                    .item(TabItem::new("Trajectory").badge("4"))
                                    .item(TabItem::new("Closable").closable(true))
                                    .selected(self.tab)
                                    .on_select(cx.listener(|this, ix: &usize, _, cx| {
                                        this.tab = *ix;
                                        cx.notify();
                                    }))
                                    .on_close(cx.listener(|this, ix: &usize, _, cx| {
                                        this.log.push(format!("close tab {ix}").into());
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(12.))
                            .child(
                                Tabs::new("tabs-s")
                                    .variant(TabsVariant::Segmented)
                                    .tab("Read only")
                                    .tab("Workspace")
                                    .tab("Full auto")
                                    .selected(self.seg)
                                    .on_select(cx.listener(|this, ix: &usize, _, cx| {
                                        this.seg = *ix;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Tabs::new("tabs-p")
                                    .variant(TabsVariant::Pill)
                                    .tab("All")
                                    .tab("Mine")
                                    .selected(self.seg % 2)
                                    .on_select(cx.listener(|this, ix: &usize, _, cx| {
                                        this.seg = *ix;
                                        cx.notify();
                                    })),
                            ),
                    )
                    // ── lists + fuzzy
                    .child(Self::section("List rows + fuzzy filter", cx))
                    .child(self.filter.clone())
                    .child(SectionHeader::new("Rooms").end_slot(IconButton::new("add-room", icons::PLUS).size(ButtonSize::Xs)))
                    .child(div().flex().flex_col().gap(px(1.)).children(matches.into_iter().map(|(ix, m)| {
                        ListRow::custom(("room", ix), HighlightedLabel::new(ROOMS[ix], m.positions))
                            .icon(if ROOMS[ix].contains("forum") { icons::FORUM } else { icons::HASH })
                            .detail(format!("score {}", m.score))
                            .selected(ix == 0)
                            .attention(ix == 2)
                            .end(Badge::count(ix))
                            .on_click(|_, _, _| {})
                    })))
                    // ── collapsible
                    .child(Self::section("Collapsible", cx))
                    .child(
                        Collapsible::text("reasoning", "Thought for 4s")
                            .header_end(Label::faint("reasoning").small())
                            .child(Label::muted("Let me look at the failing test first, then the fixture loader.")),
                    )
                    .child(
                        Collapsible::text("tool", "bash · cargo test")
                            .bordered(true)
                            .default_open(true)
                            .child(CodeBlock::new("tool-out", "running 3 tests\ntest a ... ok\ntest b ... ok").header(false)),
                    )
                    // ── code
                    .child(Self::section("Code blocks", cx))
                    .child(CodeBlock::new("code1", "let x = 42;\nprintln!(\"{x}\");").lang("rust").syntax("rust").line_numbers(true))
                    .child(CodeBlock::new("code2", "#[derive(Debug)]\nstruct S { name: &'static str } /* plain body */").lang("src/s.rs").syntax("rust"))
                    .child(
                        div()
                            .rounded(t.metrics.radius)
                            .border_1()
                            .border_color(c.border)
                            .bg(c.code_bg)
                            .child(CodeBlock::new("embedded-in", "{\"path\": \"src/lib.rs\"}").lang("Input").syntax("json").embedded())
                            .child(CodeBlock::new("embedded-out", "ok").lang("Output").embedded().header_end(Label::faint("0.2s"))),
                    )
                    .child(CodeBlock::new("diff1", SAMPLE_DIFF).lang("diff").diff(true))
                    .child(Divider::horizontal())
                    // ── markdown
                    .child(Self::section("Markdown", cx))
                    .child(Markdown::from_doc("md", self.doc.clone()))
                    .child(div().h(px(80.))),
            )
            .when(self.show_modal, |d| {
                let name_input = self.single.clone();
                d.child(
                    Modal::new("demo-modal")
                        .title("New category")
                        .description("A category is a project: a root dir + VCS + code index.")
                        .on_close(cx.listener(|this, _, _, cx| {
                            this.show_modal = false;
                            cx.notify();
                        }))
                        .child(Field::new("Name").child(name_input))
                        .child(Field::new("Path").hint("Absolute path to the project root").child(self.masked.clone()))
                        .footer(
                            div()
                                .flex()
                                .gap(px(8.))
                                .child(Button::ghost("cancel", "Cancel").on_click(cx.listener(|this, _, _, cx| {
                                    this.show_modal = false;
                                    cx.notify();
                                })))
                                .child(Button::primary("create", "Create").on_click(cx.listener(|this, _, _, cx| {
                                    this.show_modal = false;
                                    this.log.push("modal: create".into());
                                    cx.notify();
                                }))),
                        ),
                )
            })
    }
}

fn main() {
    application().run(|cx: &mut App| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        let bounds = Bounds::centered(None, size(px(1000.), px(860.)), cx);
        cx.open_window(
            WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
            |window, cx| cx.new(|cx| Gallery::new(window, cx)),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
