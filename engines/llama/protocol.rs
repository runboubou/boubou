//! A prepared chat. No session state or transport credentials cross this boundary.
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const READY: &[u8] = concat!("llama/1 ", env!("CARGO_PKG_VERSION"), " metal 8192\n").as_bytes();
pub const CONTEXT: u32 = 8192;
pub const MAX_PROMPT: usize = 2 << 20;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Prompt {
    pub messages: Vec<Value>,
    /// Function definitions and choices have the same shape as session.update.
    pub tools: Vec<Value>,
    pub tool_choice: Value,
    pub max_tokens: u32,
    pub temperature: f32,
    pub top_p: f32,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Finish {
    Stop,
    Length,
    Calls(Vec<Value>),
    Cancelled,
    Invalid,
}

#[derive(Serialize, Deserialize)]
pub enum Output {
    Count(usize),
    Text(String),
    Done(Finish),
}
