//! Whether two builds can work together. Builds used to refuse any other
//! version, so each release locked every Mac that had not restarted out of
//! the library. Now they compare this number.
//!
//! Raise it, here and in `src/ipc/fork/compat.ts`, when something a client
//! and a host exchange changes so that the other side would misread it.
//! `src/fork/compat.test.ts` fails when an exchanged shape changes and says
//! whether that is the case.

pub const COMPAT: u32 = 1;

/// The header a client names its number in; the `WebSocket` sends `?c=`.
pub const HEADER: &str = "x-rbxport-compat";

/// Why a client cannot use this host, in words for the client's screen, or
/// `None` when it can. A client from before the number existed sends none
/// and is held to the old rule, the very same version.
pub fn refusal(theirs: Option<&str>, their_version: Option<&str>, our_version: &str) -> Option<String> {
    let number = theirs.map(|c| c.parse::<u32>().unwrap_or(0));
    let agrees = match number {
        Some(number) => number == COMPAT,
        None => their_version == Some(our_version),
    };
    if agrees {
        return None;
    }
    let their_version = their_version.unwrap_or("an unknown version");
    Some(if number.unwrap_or(0) < COMPAT {
        format!("Update rbxport on this Mac. It runs {their_version}, and the library's Mac runs the newer {our_version}.")
    } else {
        format!("Update rbxport on the library's Mac. It runs {our_version}, and this Mac runs the newer {their_version}.")
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn builds_with_the_same_number_work_together_whatever_their_versions() {
        let ours = COMPAT.to_string();
        assert_eq!(refusal(Some(&ours), Some("9.9.9"), "1.0.0"), None);
        assert_eq!(refusal(Some(&ours), None, "1.0.0"), None);
    }

    #[test]
    fn a_refusal_names_the_mac_to_update() {
        let older = refusal(Some(&(COMPAT - 1).to_string()), Some("1.0.0"), "2.0.0").unwrap();
        assert!(older.starts_with("Update rbxport on this Mac.") && older.contains("1.0.0") && older.contains("2.0.0"), "{older}");
        let newer = refusal(Some(&(COMPAT + 1).to_string()), Some("3.0.0"), "2.0.0").unwrap();
        assert!(newer.starts_with("Update rbxport on the library's Mac."), "{newer}");
        assert!(refusal(Some("nonsense"), Some("3.0.0"), "2.0.0").is_some());
    }

    #[test]
    fn a_client_from_before_the_number_needs_the_same_version() {
        assert_eq!(refusal(None, Some("1.0.0"), "1.0.0"), None);
        assert!(refusal(None, Some("1.0.1"), "1.0.0").is_some());
        assert!(refusal(None, None, "1.0.0").is_some());
    }
}
