//! A macro task channel (mirrors the TypeScript BaseMacroTask).
use std::{future::Future, pin::Pin, sync::{Arc, Mutex}};
use serde_json::{Map, Value};

pub type TaskFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;

/// Variables of one macro run. Shared between tasks of the run (including
/// `function: parallel` branches), so tasks can store results for later tasks.
/// The lock is never held across an await.
#[derive(Clone, Default)]
pub struct Variables(Arc<Mutex<Map<String, Value>>>);

impl Variables {
    pub fn new(values: Map<String, Value>) -> Self { Self(Arc::new(Mutex::new(values))) }

    fn lock(&self) -> std::sync::MutexGuard<'_, Map<String, Value>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn get(&self, key: &str) -> Option<Value> { self.lock().get(key).cloned() }
    pub fn set(&self, key: impl Into<String>, value: Value) { self.lock().insert(key.into(), value); }
    pub fn remove(&self, key: &str) -> Option<Value> { self.lock().remove(key) }

    /// Copy of all variables, e.g. for interpolation or a nested macro.
    pub fn snapshot(&self) -> Map<String, Value> { self.lock().clone() }
    pub fn to_value(&self) -> Value { Value::Object(self.snapshot()) }

    /// Run a closure with mutable access; keep it short and synchronous.
    pub fn with<R>(&self, f: impl FnOnce(&mut Map<String, Value>) -> R) -> R { f(&mut self.lock()) }
}

pub trait MacroTask: Send + Sync + 'static {
    /// The `channel:` value of tasks handled by this implementation.
    fn channel(&self) -> &'static str;

    /// `data` is already interpolated. Errors are logged by the engine and do
    /// not stop the macro (same as the TypeScript behaviour).
    fn handle<'a>(&'a self, method: &'a str, data: Value, variables: &'a Variables) -> TaskFuture<'a>;
}
