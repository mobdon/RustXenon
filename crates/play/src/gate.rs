//! What holds the games right now, and why the launcher refuses to start
//! another while something does. One game at a time: two copies would fight
//! over the same save folder, controller and GPU.

use std::fmt;

/// What currently holds the games. Later holders (pipeline warm-up, an update
/// install, save editing) join as more variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner<'a> {
    /// Nothing: a game may start.
    Free,
    /// A game is running; it carries the game's title.
    Game(&'a str),
}

/// Why a start is refused, and what the player does to clear it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked {
    /// A plain sentence saying what holds the games.
    pub reason: String,
    /// The action that frees them, as the player would do it.
    pub action: &'static str,
}

impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}.", self.reason, self.action)
    }
}

impl Owner<'_> {
    /// `None` when a game may start, else why not and how to clear it.
    pub fn blocked_reason(&self) -> Option<Blocked> {
        match self {
            Owner::Free => None,
            Owner::Game(title) => Some(Blocked {
                // An unnamed game still reads as a sentence.
                reason: if title.is_empty() {
                    "A game is running.".into()
                } else {
                    format!("{title} is running.")
                },
                action: "Close the game first",
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_does_not_block() {
        assert_eq!(Owner::Free.blocked_reason(), None);
    }

    #[test]
    fn running_game_blocks_with_its_title_and_the_fix() {
        let b = Owner::Game("Test Title").blocked_reason().unwrap();
        assert_eq!(b.reason, "Test Title is running.");
        assert_eq!(b.action, "Close the game first");
        assert_eq!(
            b.to_string(),
            "Test Title is running. Close the game first."
        );
    }

    #[test]
    fn running_game_without_a_title_still_reads_as_a_sentence() {
        let b = Owner::Game("").blocked_reason().unwrap();
        assert_eq!(b.to_string(), "A game is running. Close the game first.");
    }
}
