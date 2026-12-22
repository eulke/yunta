//! Focused native GPUI workstation views: IME text input, virtualized agent
//! voice stream and steer composer, Raycast-style `Cmd+K` continuity switcher,
//! Layer 2 confirmation sheet, 7-place `tree-sitter` Plan Review & Split/Unified
//! Diff desk, 120fps Workflow DAG Canvas, and on-demand control-plane views.

pub mod canvas;
pub mod confirmation;
pub mod diff_and_plan;
pub mod factory_views;
pub mod inbox;
pub mod palette;
pub mod session_view;
pub mod text_input;
