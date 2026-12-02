//! What a form leaves for the page it sends the browser back to, which the page shows
//! once: a secret oxploy keeps only the hash of, such as a new MCP token or a temporary
//! password, or what the form turned down.
//!
//! It waits in memory only, under a random ID that the form sends the browser back with.
//! Reloading the page sends the form no more, so it makes no second secret, and finds
//! nothing left to show.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// How long what a form left waits for the page, which the browser opens right away.
const SHOWN_FOR: Duration = Duration::from_secs(5 * 60);

/// What a form left for one user's next view of a page.
struct Waiting {
    user_id: u64,
    shown: Box<dyn Any + Send>,
    at: Instant,
}

/// What the forms left, by the ID they sent the browser back with.
static WAITING: LazyLock<Mutex<HashMap<String, Waiting>>> = LazyLock::new(Mutex::default);

/// Leaves `shown` for `user_id`'s next view of the page, and returns its ID.
pub fn leave<T: Any + Send>(user_id: u64, shown: T) -> String {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).expect("the system provides random bytes");
    let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut waiting = WAITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    waiting.retain(|_, left| left.at.elapsed() < SHOWN_FOR);
    waiting.insert(
        id.clone(),
        Waiting {
            user_id,
            shown: Box::new(shown),
            at: Instant::now(),
        },
    );
    id
}

/// Takes what was left with `id` for `user_id`, if it is still there and is a `T`.
pub fn take<T: Any + Send>(user_id: u64, id: &str) -> Option<T> {
    let mut waiting = WAITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let left = waiting.get(id)?;
    if left.user_id != user_id || left.at.elapsed() >= SHOWN_FOR || !left.shown.is::<T>() {
        return None;
    }
    let left = waiting.remove(id)?;
    left.shown.downcast().ok().map(|shown| *shown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_what_was_left_once_to_its_user() {
        let id = leave(1, String::from("secret"));
        assert_eq!(take::<String>(2, &id), None);
        assert_eq!(take::<u32>(1, &id), None);
        assert_eq!(take::<String>(1, &id).as_deref(), Some("secret"));
        assert_eq!(take::<String>(1, &id), None);
    }
}
