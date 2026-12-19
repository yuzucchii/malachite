//! The skills shelf: a row of slim, rounded "books" standing on a ledge, in the app's own colours. Pure view code with
//! no protocol types: the Skills panel (`mlc-ui-app`) maps its entries to [`SkillView`] and turns [`ShelfEvent`]s into
//! requests. About 20 to 30 percent skeuomorphic on purpose: the ledge, soft shadows and spine-like tiles; everything
//! else (card, popover, buttons, chips, tooltips) is the kit's normal UI. Design, tokens, the GPUI techniques and
//! limits: docs/specs/skills-shelf.md; the offscreen harness that renders it: docs/specs/skills-shelf-proto/.
//!
//! Modules: `model` (data and plain-word labels), `palette` (theme-derived book colours), `look` (per-book size and
//! spine title), `book` (one book), `shelf` (the entity: ledge rows, animation, keyboard), `detail` (card, popover).
mod book;
mod detail;
mod look;
pub mod model;
mod palette;
#[allow(clippy::module_inception)]
mod shelf;

pub use model::{Finding, Risk as ShelfRisk, SkillState as ShelfState, SkillView};
pub use shelf::{Shelf, ShelfEvent};
