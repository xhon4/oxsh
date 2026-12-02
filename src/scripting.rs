use std::collections::HashMap;
use std::env;

/// Shell-local variables (not exported to env unless `export`ed)
pub struct ShellVars {
    vars: HashMap<String, String>,
}

impl ShellVars {
    pub fn new() -> Self {
        Self {
            vars: HashMap::new(),
        }
    }

    pub fn set(&mut self, key: &str, val: &str) {
        self.vars.insert(key.to_string(), val.to_string());
    }

    /// Get from shell vars first, then fall back to env
    pub fn resolve(&self, key: &str) -> Option<String> {
        self.vars
            .get(key)
            .cloned()
            .or_else(|| env::var(key).ok())
    }
}

// Control-flow statements are parsed over lexer tokens in `syntax::cf`
// (spec §12); main's string parsers that were here are removed, and their
// tests are ported there.
