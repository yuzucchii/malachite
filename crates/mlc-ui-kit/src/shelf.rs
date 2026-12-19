#![allow(clippy::too_many_arguments, clippy::type_complexity, clippy::module_inception, clippy::collapsible_if, clippy::manual_is_multiple_of)] // ported painting code: a coordinate per argument

//! The skeuomorphic skills shelf: a bookcase drawn with GPUI paths, gradients and procedural textures (wood grain,
//! leather, cloth, paper). Pure view code with no protocol types: the Skills panel (`mlc-ui-app`) maps its entries to
//! [`SkillView`] and turns [`ShelfEvent`]s into requests. Design, the state-to-object table and the verified GPUI
//! techniques: docs/specs/skills-shelf.md; the standalone prototype it grew from: docs/specs/skills-shelf-proto/.
//!
//! Layout of the module: `model` (data), `look` (per-book look from the name's hash), `pen` (rotated drawing
//! primitives), `texture` (procedural textures, built once), `book` / `case` (painting), `shelf` (the entity: layout,
//! animation, keyboard), `detail` (the open book and the install drawer).
mod book;
mod case;
mod detail;
mod look;
pub mod model;
mod pen;
mod shelf;
mod texture;

pub use model::{Finding, Risk as ShelfRisk, SkillState as ShelfState, SkillView};
pub use shelf::{Shelf, ShelfEvent};
