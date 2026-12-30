//! Weighted blended order-independent transparency
//! ([`Transparency::WeightedBlended`](crate::transparency::Transparency)).
//!
//! The blended meshes are drawn into two targets of their own, where no order
//! matters: a weighted sum of their colours and coverages, and the product of
//! what they let through. A fullscreen triangle then lays the average colour
//! over the picture. After McGuire and Bavoil, "Weighted Blended
//! Order-Independent Transparency" (2013), with a gentler weight.

pub mod render_pass;
pub mod shader;
