//! Semantic terminal operations; tmux is the only implementation.
mod tmux;

pub(crate) use tmux::{Backend, ClientActivity, NOT_CONTROL, command_line, connect, literal};
