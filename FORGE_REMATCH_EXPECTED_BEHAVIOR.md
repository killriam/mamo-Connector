# Rematch with a change — expected Forge behavior

**For:** the Forge (killriam/forge) maintainers
**From:** mamo-Connector, 2026-11-29
**Status:** Connector side built (not released). Items 1–2 are needed for it to work well; item 3 is a follow-up request.

## What the Connector now does

Players often want to play the same game again with one card changed. The Connector's Play tab now has a **Rematch with a change** card:

1. The player picks one `[Main]` card to take out and types the name of a card to put in.
2. The Connector writes a **new** `.dck` next to the original in Forge's commander deck folder:
   - File and `Name=`: `<original name> Rematch (<date>)`, e.g. `killriam - Elves Rematch (2026-02-15)`.
   - All other lines are copied unchanged. The removed line loses one copy (or is dropped). The new card is added as a bare `1 <Card Name>` line, with no set code or collector number, at the end of `[Main]`.
3. The player must close Forge first. The Connector then starts a **new** Forge process with the same arguments as the last launch, except `--deck`:

   ```
   gui --format commander --deck "killriam - Elves Rematch (2026-02-15)" \
       --deck2 "<opp 1>" [--deck3 ... --deck8] [--name1 ... --nameN] [--guarantee-cards-under-test]
   ```

The Connector treats Forge as having **failed to launch** if the process exits within 400 ms, and shows Forge's stderr to the player.

## Expected behavior

### 1. A deck file written just before launch is found by `Name=`
- Forge reads the deck folder at startup, so the new file is there when `--deck` is resolved.
- `--deck` matches the `[metadata] Name=` value, as it does for every other launch.
- Seats keep the same order: `--deck2` is seat 2, `--deck3` is seat 3, and so on. The `--nameN` labels stay on the same seats as in the previous game.

**Please confirm:** a bare `1 Card Name` line without `|SET|number` is valid and resolves to a default printing.

### 2. An unknown card name fails loudly at launch
The player types the card name, and the Connector can't check it against Forge's card database. If a name doesn't match any card (a typo, a non-English name, an unreleased card), Forge should:

- **Exit non-zero quickly** (well under a second is ideal, a few seconds is fine), and
- **Print to stderr** something like `Unknown card in deck "<deck name>": "<card name>"`.

What must **not** happen: Forge quietly drops the line and starts a 99-card game, or opens the lobby with an "invalid deck" note the Connector can't see. Either way the player would think they're testing the new card when they aren't.

If failing fast at the CLI is hard to do, a stable one-line message in Forge's log that the Connector can read also works. Please tell us which you'll do.

### 3. Follow-up: rematch without closing Forge
Today the button stays disabled while Forge is running, because a running Forge doesn't see the new `.dck` and a second launch would start a second Forge. What we'd like:

- **Single-instance handoff:** when a second `gui ...` launch finds Forge already running, it passes its arguments to the running instance and exits 0. The running instance then:
  1. Reloads the deck folder from disk (at least the decks named in the arguments).
  2. Starts a new match with those seats and decks. If a match is still in progress, it asks the player before leaving it.
- Any way for the Connector to tell that the handoff happened (exit code, stdout line) is fine. We'll take whatever you prefer.

Until this exists, the Connector keeps the "close Forge first" rule. Nothing on our side depends on item 3.

## Out of scope
- The rematch deck is a local test copy only. It's never uploaded as a deck revision. The next MaMo download of the original deck deletes it, because it shares the original's base name.
- Uploaded game logs for a rematch carry the rematch deck name. That name has no MaMo deck mapping yet, so the game isn't attributed to the MaMo deck. This is intended for now, since the deck differs by one card.

## Acceptance checks (Forge side)
1. With a deck file written to the folder one second before launch, `--deck "<its Name=>"` seats it as player 1.
2. A deck containing `1 Notacard Xyz` makes Forge exit non-zero with the card name in stderr.
3. (Item 3) With Forge open on the main screen, a second `gui --deck ...` launch starts a match in the existing window and the second process exits 0.
