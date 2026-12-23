//! What a frame with code blocks costs (docs/perf.md): layout, prepaint and paint on the test platform, no GPU.
//! The timings are printed (`--nocapture`), never asserted.

use std::time::Instant;

use gpui::{Context, IntoElement, Render, SharedString, TestAppContext, Window, div, prelude::*, px, size};
use mlc_ui_kit::CodeBlock;

struct Blocks {
    code: SharedString,
    kind: &'static str,
}

impl Render for Blocks {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().flex().flex_col().children((0..4usize).map(|i| {
            let block = CodeBlock::new(("block", i), self.code.clone()).embedded().max_height(px(190.)).nowrap();
            match self.kind {
                "numbered" => block.syntax("rust").line_numbers(true).first_line(120),
                "diff" => block.diff(true),
                "highlighted" => block.syntax("rust"),
                _ => block,
            }
        }))
    }
}

#[gpui::test]
fn frames_with_code_blocks(cx: &mut TestAppContext) {
    cx.update(mlc_ui_kit::init);
    let line = |i: usize| format!("    let value_{i} = compute(\"name {i}\", {i}) + other.field; // what it is for\n");
    let code: String = (0..200).map(line).collect();
    let diff: String = (0..200).map(|i| format!("{}{}", ["-", "+", " "][i % 3], line(i))).collect();
    for (kind, code) in [("plain", &code), ("highlighted", &code), ("numbered", &code), ("diff", &diff)] {
        let code = SharedString::from(code.clone());
        let (_, vcx) = cx.add_window_view(|_, _| Blocks { code, kind });
        vcx.simulate_resize(size(px(1000.), px(800.)));
        let mut ms: Vec<f64> = (0..60)
            .map(|_| {
                let t = Instant::now();
                vcx.update(|window, _| window.refresh());
                vcx.run_until_parked();
                t.elapsed().as_secs_f64() * 1000.
            })
            .collect();
        ms.sort_by(f64::total_cmp);
        println!("PERF 4 blocks of 200 lines, {kind}: p50={:.2}ms p95={:.2}ms", ms[30], ms[57]);
    }
}
