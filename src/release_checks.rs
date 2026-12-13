use serde_json::{Value, json};

pub(crate) fn with_rust_gates(mut report: Value) -> Value {
    report["rust_gates"] = json!("NOT_ACCEPTED");
    report["rust_gates_note"] = json!(
        "The Rust release gates have not been accepted. Treat this as an unsigned development build."
    );
    report
}

pub(crate) fn check_launcher_path(path: &str) -> Result<(), &'static str> {
    if path.contains(' ') {
        return Err("The folder path contains a space. Move Sora Commander to a folder without spaces.");
    }
    if path.chars().any(|ch| ch.is_control() || matches!(ch, '&' | '%' | '^' | '!' | '(' | ')' | '"' | '<' | '>' | '|')) {
        return Err("The folder path contains an unsupported character.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_launcher_path;

    #[test]
    fn launcher_path_rejects_cmd_metacharacters() {
        assert!(check_launcher_path(r"D:\Synthetic\Checkout").is_ok());
        assert_eq!(
            check_launcher_path(r"D:\Synthetic\A&B"),
            Err("The folder path contains an unsupported character."),
        );
    }
}
