// SPDX-License-Identifier: GPL-2.0-or-later
//! What the cooks of the GoldSrc ports (Half-Life and Counter-Strike) share.
//!
//! The two games began as one map cook and each grew its own rooms, logic and formats around the
//! same middle. That middle is here once: reading a BSP version 30 file, cutting textures to the
//! console's palettes, turning faces into triangles that the affine rasteriser can draw, reading
//! the entity text, and sampling studio models. Everything that writes a game's own room format
//! stays with the game.
//!
//! A function here decides bytes on a disc. Change one only together with a comparison of every
//! cooked map of both games.

#![allow(
    clippy::manual_checked_ops,
    clippy::needless_range_loop,
    clippy::type_complexity,
    clippy::unnecessary_sort_by,
    reason = "moved unchanged from the games, whose maps are compared byte for byte"
)]

pub mod bsp;
pub mod ents;
pub mod hma1;
pub mod mesh;
pub mod model;
pub mod planes;
pub mod seated;
pub mod spawn;
pub mod support;
pub mod testmap;
pub mod texture;
