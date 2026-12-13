//! A game's name, read out of a file's own name.
//!
//! Not every recorder keeps a folder per game. Some write every clip into one
//! folder and put the game in the file's name instead: `VALORANT - ace.mp4`,
//! `Counter-Strike 2 2026-10-21 20-15-33.mp4`. A folder can be told where in
//! the name the game is, with a pattern:
//!
//! - `{game}` is the game's name. It takes the shortest stretch that lets the
//!   rest of the pattern fit, so in `{game} - *` it ends at the first ` - `.
//! - `*` is anything, or nothing. So is any other `{word}`, so a pattern
//!   written the way a title template is, `{game} - {date}`, still reads.
//! - `#` is one digit.
//! - Everything else is itself, without regard to case.
//!
//! The whole name has to fit, without its extension; or with it, for a
//! pattern that spells one out.

use std::path::Path;

/// What a folder reads names with until somebody writes their own: the game,
/// then a spaced dash, then whatever the recorder adds.
pub const DEFAULT: &str = "{game} - *";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Text(Vec<char>),
    Game,
    Any,
    Digit,
}

/// A pattern, read and checked. See the module's notes for what it can say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    parts: Vec<Part>,
}

impl Pattern {
    /// Read a pattern. Refused, with what to do about it, when it does not
    /// say where the game is, or says it twice.
    pub fn parse(text: &str) -> Result<Pattern, String> {
        let chars: Vec<char> = text.trim().chars().collect();
        let mut parts: Vec<Part> = Vec::new();
        let mut text: Vec<char> = Vec::new();
        let mut games = 0;

        fn push(parts: &mut Vec<Part>, text: &mut Vec<char>, part: Part) {
            if !text.is_empty() {
                parts.push(Part::Text(std::mem::take(text)));
            }
            // Two wildcards in a row say no more than one does.
            if part == Part::Any && parts.last() == Some(&Part::Any) {
                return;
            }
            parts.push(part);
        }

        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '{' => {
                    let word = chars[i + 1..]
                        .iter()
                        .position(|&c| c == '}')
                        .map(|close| chars[i + 1..i + 1 + close].iter().collect::<String>());
                    match word {
                        Some(word) if word.trim().eq_ignore_ascii_case("game") => {
                            games += 1;
                            push(&mut parts, &mut text, Part::Game);
                            i += word.chars().count() + 2;
                        }
                        Some(word)
                            if !word.is_empty()
                                && word.chars().all(|c| c.is_alphanumeric() || c == '_') =>
                        {
                            push(&mut parts, &mut text, Part::Any);
                            i += word.chars().count() + 2;
                        }
                        // Not a token: a brace, as typed.
                        _ => {
                            text.push('{');
                            i += 1;
                        }
                    }
                }
                '*' => {
                    push(&mut parts, &mut text, Part::Any);
                    i += 1;
                }
                '#' => {
                    push(&mut parts, &mut text, Part::Digit);
                    i += 1;
                }
                c => {
                    text.push(c);
                    i += 1;
                }
            }
        }
        if !text.is_empty() {
            parts.push(Part::Text(text));
        }

        match games {
            0 => Err("Put {game} where the game's name is in the file name, as in {game} - *.".into()),
            1 => Ok(Pattern { parts }),
            _ => Err("Use {game} only once.".into()),
        }
    }

    /// The game's name in `name`, or None when the name does not fit.
    pub fn game_in(&self, name: &str) -> Option<String> {
        let chars: Vec<char> = name.chars().collect();
        let mut failed = vec![false; (self.parts.len() + 1) * (chars.len() + 1)];
        let mut found = None;
        if !self.fits(0, &chars, 0, &mut failed, &mut found) {
            return None;
        }
        let (start, end) = found?;
        let game = chars[start..end].iter().collect::<String>().trim().to_string();
        (!game.is_empty()).then_some(game)
    }

    /// The game's name in a file's name: without its extension, or with it
    /// when that is the only way the pattern fits.
    pub fn game_in_file(&self, file: &Path) -> Option<String> {
        let stem = file.file_stem().and_then(|s| s.to_str());
        let whole = file.file_name().and_then(|s| s.to_str());
        stem.and_then(|s| self.game_in(s)).or_else(|| whole.and_then(|s| self.game_in(s)))
    }

    /// Whether `text` from `at` on fits the parts from `part` on. `{game}`
    /// tries its shortest stretch first and a wildcard its longest, so the
    /// game comes out as short as the rest allows. Positions already known
    /// not to fit are remembered, which keeps a pattern with several
    /// wildcards from trying the same thing over and over.
    fn fits(
        &self,
        part: usize,
        text: &[char],
        at: usize,
        failed: &mut Vec<bool>,
        found: &mut Option<(usize, usize)>,
    ) -> bool {
        let Some(this) = self.parts.get(part) else {
            return at == text.len();
        };
        let key = part * (text.len() + 1) + at;
        if failed[key] {
            return false;
        }
        let fits = match this {
            Part::Text(want) => {
                let end = at + want.len();
                end <= text.len()
                    && want.iter().zip(&text[at..end]).all(|(a, b)| same_letter(*a, *b))
                    && self.fits(part + 1, text, end, failed, found)
            }
            Part::Digit => {
                at < text.len()
                    && text[at].is_ascii_digit()
                    && self.fits(part + 1, text, at + 1, failed, found)
            }
            Part::Any => (at..=text.len()).rev().any(|end| self.fits(part + 1, text, end, failed, found)),
            Part::Game => (at + 1..=text.len()).any(|end| {
                let fits = self.fits(part + 1, text, end, failed, found);
                if fits {
                    *found = Some((at, end));
                }
                fits
            }),
        };
        if !fits {
            failed[key] = true;
        }
        fits
    }
}

fn same_letter(a: char, b: char) -> bool {
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(pattern: &str, name: &str) -> Option<String> {
        Pattern::parse(pattern).unwrap().game_in(name)
    }

    /// The pattern from the report that asked for this: everything before
    /// " - " is the game.
    #[test]
    fn the_game_is_whatever_comes_before_the_dash() {
        assert_eq!(game(DEFAULT, "VALORANT - ace on ascent").as_deref(), Some("VALORANT"));
        assert_eq!(game(DEFAULT, "ARC Raiders - extraction").as_deref(), Some("ARC Raiders"));
    }

    /// A hyphen inside the name is not the separator, and a second separator
    /// further on belongs to the rest of the name.
    #[test]
    fn the_game_ends_at_the_first_place_the_rest_fits() {
        assert_eq!(game(DEFAULT, "Counter-Strike 2 - clutch").as_deref(), Some("Counter-Strike 2"));
        assert_eq!(game(DEFAULT, "Halo Infinite - ranked - 2v1").as_deref(), Some("Halo Infinite"));
    }

    #[test]
    fn a_name_that_does_not_fit_has_no_game() {
        assert_eq!(game(DEFAULT, "Replay 2026-10-21 20-15-33"), None);
        assert_eq!(game(DEFAULT, " - only a dash"), None, "the game cannot be empty");
        assert_eq!(game(DEFAULT, "   - blank"), None, "nor only spaces");
    }

    #[test]
    fn text_in_the_pattern_matches_without_regard_to_case() {
        assert_eq!(game("{game}_REPLAY_*", "Valorant_replay_2026.10.21").as_deref(), Some("Valorant"));
    }

    /// For names that put a date straight after the game, as Xbox Game Bar's do.
    #[test]
    fn a_hash_is_one_digit() {
        let pattern = "{game} ####-##-## *";
        assert_eq!(
            game(pattern, "Counter-Strike 2 2026-10-21 20-15-33").as_deref(),
            Some("Counter-Strike 2")
        );
        assert_eq!(game(pattern, "Minecraft 2026-10-21 20-15-33").as_deref(), Some("Minecraft"));
        assert_eq!(game(pattern, "Minecraft clip 20-15-33"), None);
    }

    /// Written the way a title template is, which is how the report tried it.
    #[test]
    fn any_other_token_stands_for_anything() {
        assert_eq!(game("{game} - {date}", "VALORANT - 2026-10-21").as_deref(), Some("VALORANT"));
        assert_eq!(game("{filename} ({game})", "ace on ascent (VALORANT)").as_deref(), Some("VALORANT"));
    }

    /// With the game last, the wildcard before it takes all it can.
    #[test]
    fn a_game_at_the_end_is_after_the_last_separator() {
        assert_eq!(game("* - {game}", "2026-10-21 - clutch - VALORANT").as_deref(), Some("VALORANT"));
    }

    #[test]
    fn a_pattern_has_to_say_where_the_game_is_once() {
        assert!(Pattern::parse("* - *").unwrap_err().contains("{game}"));
        assert!(Pattern::parse("{game} - {game}").unwrap_err().contains("once"));
        assert!(Pattern::parse(" { Game } - *").is_ok(), "spacing and case inside the braces");
    }

    #[test]
    fn a_brace_that_is_not_a_token_is_just_a_brace() {
        assert_eq!(game("{game} {1v1 *", "VALORANT {1v1 ace").as_deref(), Some("VALORANT"));
    }

    #[test]
    fn the_extension_is_left_off_unless_the_pattern_spells_it_out() {
        let pattern = Pattern::parse(DEFAULT).unwrap();
        assert_eq!(pattern.game_in_file(Path::new("/clips/VALORANT - ace.mp4")).as_deref(), Some("VALORANT"));
        let spelled = Pattern::parse("{game}.mp4").unwrap();
        assert_eq!(spelled.game_in_file(Path::new("/clips/VALORANT.mp4")).as_deref(), Some("VALORANT"));
    }

    /// Wildcards on either side of many repeats must not take forever to say no.
    #[test]
    fn a_pattern_full_of_wildcards_answers_quickly() {
        let pattern = Pattern::parse("*a*a*a*a*{game}*a*a*a*b").unwrap();
        let name = "a".repeat(250);
        let started = std::time::Instant::now();
        assert_eq!(pattern.game_in(&name), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }
}
