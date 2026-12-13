use rmcp::model::Tool;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write;

pub struct Catalog {
    names: Vec<String>,
    digest: String,
}

impl Catalog {
    pub fn from_tools(mut tools: Vec<Tool>) -> Result<Self, &'static str> {
        if tools.len() > 96 {
            return Err("Local tool catalog exceeds its entry limit.");
        }
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        if tools.windows(2).any(|pair| pair[0].name == pair[1].name) {
            return Err("Duplicate local tool registration.");
        }
        let names = tools.iter().map(|tool| tool.name.to_string()).collect();
        let mut definitions = json!(tools.iter().map(|tool| {
            json!({"name": tool.name, "input_schema": &*tool.input_schema})
        }).collect::<Vec<_>>());
        definitions.sort_all_objects();
        let serialized = serde_json::to_string(&definitions).map_err(|_| "Catalog serialization failed.")?;
        // Python's ensure_ascii=True uses lowercase escapes and surrogate pairs.
        let mut canonical = String::with_capacity(serialized.len());
        for ch in serialized.chars() {
            if ch <= '\x7e' {
                canonical.push(ch);
            } else {
                let mut units = [0; 2];
                for value in ch.encode_utf16(&mut units) {
                    write!(&mut canonical, "\\u{value:04x}").map_err(|_| "Catalog serialization failed.")?;
                }
            }
            if canonical.len() > 128 * 1024 {
                return Err("Local tool catalog exceeds its byte limit.");
            }
        }
        let hash = Sha256::digest(canonical.as_bytes());
        let mut digest = String::with_capacity(hash.len() * 2);
        for byte in hash {
            write!(&mut digest, "{byte:02x}").map_err(|_| "Catalog serialization failed.")?;
        }
        Ok(Self { names, digest })
    }

    pub fn count(&self) -> usize {
        self.names.len()
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn snapshot(&self, read_roots_configured: bool) -> Value {
        json!({
            "status": "LOCAL_REGISTRATION_SNAPSHOT",
            "registered_tool_count": self.count(),
            "registered_tool_names": self.names,
            "tool_schema_sha256": self.digest(),
            "installed_distribution_version": env!("CARGO_PKG_VERSION"),
            "read_roots_configured": read_roots_configured,
            "edit_pilot_attached": false,
            "chatgpt_tool_visibility": "UNVERIFIED",
            "protected_broker_acceptance": "NOT_ESTABLISHED_BY_CATALOG"
        })
    }
}
