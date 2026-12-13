//! Local validation of Owner-supplied OGF cue data.
const ACTIONS: &[&str] = &["none", "wave", "nod", "shake_head", "small_guts_pose", "celebrate"];
const EMOTIONS: &[&str] = &["neutral", "happy", "excited", "curious", "surprised", "concerned", "sad", "proud"];
const GAZES: &[&str] = &["neutral", "user", "content", "away"];
pub const INVALID: &str = "InvalidOgfCue";

pub struct OgfCue<'a> {
    pub session_id: &'a str,
    pub action: &'a str,
    pub emotion: &'a str,
    pub intensity: f64,
    pub gaze: &'a str,
    pub message: Option<&'a str>,
    pub ttl_ms: u32,
    pub wait_seconds: f64,
}

impl OgfCue<'_> {
    /// Validate data only. Protected sequence reservation and Owner review
    /// must occur independently before a live cue can be prepared.
    pub fn validate(&self) -> Result<(), &'static str> {
        let uuid = self.session_id.as_bytes();
        if uuid.len() != 36 || !uuid.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) { *byte == b'-' } else { byte.is_ascii_hexdigit() }
        }) || !ACTIONS.contains(&self.action)
            || !EMOTIONS.contains(&self.emotion)
            || !GAZES.contains(&self.gaze)
            || !(0.0..=1.0).contains(&self.intensity)
            || !(100..=10_000).contains(&self.ttl_ms)
            || !(0.0..=90.0).contains(&self.wait_seconds)
            || self.message.is_some_and(|text| text.chars().count() > 120 || text.chars().any(char::is_control))
        {
            return Err(INVALID);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(message: Option<&str>) -> OgfCue<'_> {
        OgfCue {
            session_id: "12345678-Aa00-0000-0000-1234567890Ab",
            action: "nod", emotion: "curious", gaze: "content", intensity: 1.0,
            message, ttl_ms: 3000, wait_seconds: 50.0,
        }
    }

    #[test]
    fn cue_validates_ranges_unicode_and_semantic_values_without_external_effects() {
        let exact = "\u{65e5}".repeat(120);
        let large = "\u{65e5}".repeat(121);
        assert_eq!(sample(Some(&exact)).validate(), Ok(()));
        for cue in [
            OgfCue { ttl_ms: 100, wait_seconds: 0.0, intensity: 0.0, ..sample(None) },
            OgfCue { ttl_ms: 10000, wait_seconds: 90.0, ..sample(None) },
        ] { assert_eq!(cue.validate(), Ok(())); }
        for cue in [
            sample(Some(&large)), sample(Some("line\nbreak")), sample(Some("\u{85}")),
            OgfCue { session_id:"invalid", ..sample(None) },
            OgfCue { action:"unsupported", ..sample(None) },
            OgfCue { emotion:"unsupported", ..sample(None) },
            OgfCue { gaze:"unsupported", ..sample(None) },
            OgfCue { intensity:f64::NAN, ..sample(None) },
            OgfCue { ttl_ms:99, ..sample(None) },
            OgfCue { wait_seconds:90.1, ..sample(None) },
        ] { assert_eq!(cue.validate(), Err(INVALID)); }
    }

    #[test]
    fn ogf_cue_numeric_and_unicode_validation_matches_python_boundaries() {
        for intensity in [-0.01, 1.01, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(OgfCue { intensity, ..sample(None) }.validate(), Err(INVALID));
        }
        for wait_seconds in [-0.01, 90.01, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(OgfCue { wait_seconds, ..sample(None) }.validate(), Err(INVALID));
        }
        assert_eq!(OgfCue { ttl_ms: 10_001, ..sample(None) }.validate(), Err(INVALID));
        for code in (0..=31).chain(127..=159) {
            let message = char::from_u32(code).unwrap().to_string();
            assert_eq!(sample(Some(&message)).validate(), Err(INVALID));
        }
        for message in ["", " ", "~", "\u{a0}", "\u{2028}", &"🧪".repeat(120)] {
            assert_eq!(sample(Some(message)).validate(), Ok(()));
        }
        assert_eq!(sample(Some(&"🧪".repeat(121))).validate(), Err(INVALID));
        for session_id in ["12345678-Aa00-0000-0000-1234567890A", "g2345678-Aa00-0000-0000-1234567890Ab"] {
            assert_eq!(OgfCue { session_id, ..sample(None) }.validate(), Err(INVALID));
        }
    }
}
