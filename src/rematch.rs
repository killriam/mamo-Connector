//! "Rematch with a change": play the last Forge game again with one card swapped.
//!
//! Every Connector launch of Forge goes through `forge::launch_forge_from_settings_with_named_seats`,
//! which records its arguments here (`record_launch`). The Play tab then offers to swap one main
//! deck card of that deck and start Forge again with the same opponents and seats.
//!
//! The swap is written to a separate local copy (`<deck name> Rematch (<date>).dck`), never to
//! the MaMo deck and never over the downloaded `.dck`. Because the copy's file name starts with
//! the original deck's base name, the next MaMo download of that deck deletes it again (see
//! `deck::write_deck_file`) — a rematch deck is a throwaway test, not a new deck revision.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow};

/// The arguments of the last Forge launch, as given to
/// `launch_forge_from_settings_with_named_seats`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastLaunch {
    /// Seat 1's deck: a `.dck` path or a deck stem in Forge's deck folder.
    pub deck_path: String,
    pub opponent_paths: Vec<String>,
    pub seat_names: Vec<Option<String>>,
    pub guarantee_cards_under_test: bool,
}

static LAST_LAUNCH: Mutex<Option<LastLaunch>> = Mutex::new(None);

/// Remembers a successful launch that had a deck for seat 1. Deck-less launches are ignored, so
/// they don't hide the last game that can be replayed.
pub fn record_launch(launch: LastLaunch) {
    if let Ok(mut last) = LAST_LAUNCH.lock() {
        *last = Some(launch);
    }
}

/// The last launch that can be replayed, if any happened since the Connector started.
pub fn last_launch() -> Option<LastLaunch> {
    LAST_LAUNCH.lock().ok().and_then(|last| last.clone())
}

/// The `[Main]` card names of a `.dck`, in file order, without duplicates.
pub fn main_deck_card_names(content: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in section_lines(content, "main") {
        if let Some((_, name)) = parse_card_line(line) {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                names.push(name);
            }
        }
    }
    names
}

/// Returns `content` with one copy of `remove` taken out of `[Main]` and one `add` put in, and
/// the `[metadata]` name marked as a rematch (see `rematch_deck_name`). Everything else (other
/// sections, metadata fields, set codes on untouched lines) is kept byte for byte, because
/// Forge's `.dck` parser is strict.
pub fn swap_card(content: &str, remove: &str, add: &str) -> Result<String> {
    let add = crate::deck::front_face_name(add.trim()).trim();
    if add.is_empty() {
        return Err(anyhow!("Type the name of the card to put in."));
    }
    // ponytail: the name is not checked against Forge's card database, so a typo only shows up
    // when Forge loads the deck (see FORGE_REMATCH_EXPECTED_BEHAVIOR.md item 2). Upgrade path:
    // look the name up via MaMo's card search (Oracle names) before writing the file.
    if add.contains('|') || add.contains('[') || add.contains('\n') {
        return Err(anyhow!("A card name cannot contain '|', '[' or line breaks."));
    }
    // Commander decks are singleton: a second copy would make Forge's lobby reject the deck.
    // ponytail: only basic lands are exempt — cards like Relentless Rats that allow any number
    // are refused too. Upgrade path: ask MaMo's card data for "any number" cards.
    let already_in_deck = main_deck_card_names(content)
        .into_iter()
        .chain(section_lines(content, "commander").filter_map(|l| parse_card_line(l).map(|(_, n)| n)))
        .any(|n| n.eq_ignore_ascii_case(add));
    if already_in_deck && !is_basic_land(add) && !add.eq_ignore_ascii_case(remove.trim()) {
        return Err(anyhow!("'{add}' is already in the deck — a Commander deck holds one copy of each card."));
    }

    let mut out: Vec<String> = Vec::new();
    let mut section = String::new();
    let mut removed = false;
    let mut added = false;
    let mut renamed = false;

    for raw in content.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            // Leaving [Main]: the new card goes at its end.
            if section == "main" && !added {
                out.push(format!("1 {add}"));
                added = true;
            }
            section = line[1..line.len() - 1].trim().to_lowercase();
            out.push(raw.to_string());
            continue;
        }
        match section.as_str() {
            "metadata" if !renamed => {
                if let Some((key, value)) = line.split_once('=') {
                    if key.trim().eq_ignore_ascii_case("name") {
                        out.push(format!("Name={}", rematch_deck_name(value.trim())));
                        renamed = true;
                        continue;
                    }
                }
                out.push(raw.to_string());
            }
            "main" if !removed => match parse_card_line(line) {
                Some((qty, name)) if name.eq_ignore_ascii_case(remove.trim()) => {
                    removed = true;
                    if qty > 1 {
                        let rest = line.split_once(' ').map(|(_, r)| r).unwrap_or("");
                        out.push(format!("{} {rest}", qty - 1));
                    }
                }
                _ => out.push(raw.to_string()),
            },
            _ => out.push(raw.to_string()),
        }
    }
    if section == "main" && !added {
        out.push(format!("1 {add}"));
        added = true;
    }

    if !removed {
        return Err(anyhow!("'{}' is not in the main deck.", remove.trim()));
    }
    if !added {
        return Err(anyhow!("The deck file has no [Main] section."));
    }
    if !renamed {
        return Err(anyhow!("The deck file has no Name= in [metadata]."));
    }
    let swapped = out.join("\n") + "\n";
    // A card taken out of the deck must also leave `CardsUnderTest=`: Forge's opening-hand
    // guarantee deals the cards listed there even when they are no longer in [Main].
    let still_in_deck = main_deck_card_names(&swapped)
        .iter()
        .any(|n| n.eq_ignore_ascii_case(remove.trim()));
    if still_in_deck {
        return Ok(swapped);
    }
    Ok(drop_from_cards_under_test(&swapped, remove.trim()))
}

/// Removes `card` from the `[metadata]` `CardsUnderTest=` list (`; `-separated, as the backend's
/// Forge export writes it), and drops the line when nothing is left.
fn drop_from_cards_under_test(content: &str, card: &str) -> String {
    let mut section = String::new();
    let mut out: Vec<String> = Vec::new();
    for raw in content.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_lowercase();
        } else if section == "metadata" {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim().eq_ignore_ascii_case("CardsUnderTest") {
                    let kept: Vec<&str> = value
                        .split(';')
                        .map(str::trim)
                        .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(card))
                        .collect();
                    if !kept.is_empty() {
                        out.push(format!("{}={}", key.trim(), kept.join("; ")));
                    }
                    continue;
                }
            }
        }
        out.push(raw.to_string());
    }
    out.join("\n") + "\n"
}

/// `killriam - Deck (2026-02-15)` -> `killriam - Deck Rematch (2026-02-15)`. The date stays last
/// so the name keeps the shape the rest of the Connector expects; an existing rematch name is
/// kept as is, so swapping again builds on the same copy instead of `Rematch Rematch`.
pub fn rematch_deck_name(name: &str) -> String {
    let name = name.trim();
    let (base, date) = match name.rfind(" (") {
        Some(idx) if is_date_suffix(&name[idx..]) => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    };
    if base.ends_with(" Rematch") {
        return name.to_string();
    }
    format!("{base} Rematch{date}")
}

/// Writes the swapped copy of `deck_file` next to it and returns the new file's path.
pub fn write_rematch_deck(deck_file: &Path, remove: &str, add: &str) -> Result<PathBuf> {
    let content = std::fs::read_to_string(deck_file)
        .with_context(|| format!("Could not read the deck file {}", deck_file.display()))?;
    let swapped = swap_card(&content, remove, add)?;
    let name = swapped
        .lines()
        .find_map(|l| l.strip_prefix("Name="))
        .map(str::trim)
        .ok_or_else(|| anyhow!("The swapped deck has no name."))?;
    let dir = deck_file
        .parent()
        .ok_or_else(|| anyhow!("The deck file has no folder."))?;
    let path = dir.join(format!("{}.dck", crate::deck::sanitize_filename(name)));
    std::fs::write(&path, swapped)
        .with_context(|| format!("Could not write the rematch deck {}", path.display()))?;
    Ok(path)
}

fn is_basic_land(name: &str) -> bool {
    let name = name.trim();
    let name = name.strip_prefix("Snow-Covered ").unwrap_or(name);
    ["Plains", "Island", "Swamp", "Mountain", "Forest", "Wastes"]
        .iter()
        .any(|b| b.eq_ignore_ascii_case(name))
}

fn is_date_suffix(s: &str) -> bool {
    // " (YYYY-MM-DD)"
    let Some(inner) = s.strip_prefix(" (").and_then(|r| r.strip_suffix(')')) else {
        return false;
    };
    inner.len() == 10 && inner.chars().all(|c| c.is_ascii_digit() || c == '-')
}

fn section_lines<'a>(content: &'a str, wanted: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    let mut section = String::new();
    content.lines().filter_map(move |raw| {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_lowercase();
            return None;
        }
        (section == wanted && !line.is_empty()).then_some(line)
    })
}

/// `2 Sol Ring|C21|12` -> `(2, "Sol Ring")`.
fn parse_card_line(line: &str) -> Option<(u32, String)> {
    let (qty, rest) = line.split_once(' ')?;
    let qty = qty.trim().parse::<u32>().ok().filter(|q| *q > 0)?;
    let name = rest.split('|').next()?.trim();
    (!name.is_empty()).then(|| (qty, name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DECK: &str = "[metadata]\nName=killriam - Elves (2026-02-15)\nNewCardsSinceLastRevision=Sol Ring\n[Commander]\n1 Lathril, Blade of the Elves|KHC|1\n[Main]\n1 Sol Ring|C21|12\n2 Forest|ZNR|1\n1 Llanowar Elves\n";

    #[test]
    fn swap_removes_one_copy_adds_card_and_renames() {
        let out = swap_card(DECK, "llanowar elves", "Elvish Mystic").expect("swap");
        assert!(out.contains("Name=killriam - Elves Rematch (2026-02-15)\n"));
        assert!(!out.contains("Llanowar Elves"));
        assert!(out.ends_with("1 Elvish Mystic\n"));
        // Untouched lines keep their set codes; other metadata is kept.
        assert!(out.contains("1 Sol Ring|C21|12\n"));
        assert!(out.contains("NewCardsSinceLastRevision=Sol Ring\n"));
        assert!(out.contains("1 Lathril, Blade of the Elves|KHC|1\n"));
    }

    #[test]
    fn swap_drops_removed_card_from_cards_under_test() {
        let deck = "[metadata]\nName=k - Fleet (2026-11-29)\nCardsUnderTest=Displacer Kitten; Sol Ring\n[Main]\n1 Displacer Kitten\n1 Sol Ring\n";
        let out = swap_card(deck, "Displacer Kitten", "Arcane Signet").expect("swap");
        assert!(out.contains("CardsUnderTest=Sol Ring\n"));
        let out = swap_card(&out, "Sol Ring", "Mind Stone").expect("swap");
        assert!(!out.contains("CardsUnderTest"));
    }

    #[test]
    fn swap_keeps_cards_under_test_while_a_copy_remains() {
        let deck = "[metadata]\nName=k - Fleet\nCardsUnderTest=Forest\n[Main]\n2 Forest\n";
        let out = swap_card(deck, "Forest", "Island").expect("swap");
        assert!(out.contains("CardsUnderTest=Forest\n"));
    }

    #[test]
    fn swap_refuses_a_second_copy_except_basic_lands() {
        let err = swap_card(DECK, "Llanowar Elves", "sol ring").unwrap_err();
        assert!(err.to_string().contains("already in the deck"));
        let err = swap_card(DECK, "Sol Ring", "Lathril, Blade of the Elves").unwrap_err();
        assert!(err.to_string().contains("already in the deck"));
        assert!(swap_card(DECK, "Sol Ring", "Forest").is_ok());
        assert!(swap_card(DECK, "Sol Ring", "Snow-Covered Forest").is_ok());
    }

    #[test]
    fn swap_decrements_multiple_copies() {
        let out = swap_card(DECK, "Forest", "Island").expect("swap");
        assert!(out.contains("1 Forest|ZNR|1\n"));
        assert!(out.contains("1 Island\n"));
    }

    #[test]
    fn swap_adds_at_end_of_main_when_a_section_follows() {
        let deck = format!("{DECK}[Sideboard]\n1 Plains\n");
        let out = swap_card(&deck, "Sol Ring", "Arcane Signet").expect("swap");
        assert!(out.contains("1 Llanowar Elves\n1 Arcane Signet\n[Sideboard]\n"));
    }

    #[test]
    fn swap_never_removes_the_commander() {
        let err = swap_card(DECK, "Lathril, Blade of the Elves", "Island").unwrap_err();
        assert!(err.to_string().contains("not in the main deck"));
    }

    #[test]
    fn swap_rejects_empty_or_unsafe_names_and_uses_front_face() {
        assert!(swap_card(DECK, "Sol Ring", "  ").is_err());
        assert!(swap_card(DECK, "Sol Ring", "Bad|Name").is_err());
        let out = swap_card(DECK, "Sol Ring", "Brightclimb Pathway // Grimclimb Pathway").expect("swap");
        assert!(out.contains("1 Brightclimb Pathway\n"));
    }

    #[test]
    fn rematch_name_keeps_date_last_and_is_idempotent() {
        assert_eq!(rematch_deck_name("a - Elves (2026-02-15)"), "a - Elves Rematch (2026-02-15)");
        assert_eq!(rematch_deck_name("a - Elves Rematch (2026-02-15)"), "a - Elves Rematch (2026-02-15)");
        assert_eq!(rematch_deck_name("Local Deck"), "Local Deck Rematch");
        assert_eq!(rematch_deck_name("Deck (Foil)"), "Deck (Foil) Rematch");
    }

    #[test]
    fn main_deck_names_skip_commander_and_duplicates() {
        let deck = format!("{DECK}1 sol ring\n");
        assert_eq!(main_deck_card_names(&deck), vec!["Sol Ring", "Forest", "Llanowar Elves"]);
    }

    #[test]
    fn rematch_file_is_written_next_to_the_original() {
        let dir = std::env::temp_dir().join(format!("mamo-rematch-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let original = dir.join("killriam - Elves (2026-02-15).dck");
        std::fs::write(&original, DECK).expect("write");
        let path = write_rematch_deck(&original, "Sol Ring", "Arcane Signet").expect("rematch");
        assert_eq!(path, dir.join("killriam - Elves Rematch (2026-02-15).dck"));
        // The original is untouched.
        assert_eq!(std::fs::read_to_string(&original).expect("read"), DECK);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

