# Rematch with a change — expected Forge behavior

**For:** the Forge (killriam/forge) maintainers
**From:** mamo-Connector, 2026-11-29
**Status (2026-12-06):** All items are done and released, in Forge `replay-Features` (replay-features-latest) and Connector v0.3.49. The cards-under-test bug was fixed 2026-11-29, item 1 was confirmed, and items 2 and 3 were built 2026-12-06. Each section below begins with a note on what was done, followed by the original request.

## What the Connector now does

Players often want to play the same game again with one card changed. The Connector's Play tab now has a **Rematch with a change** card:

1. The player picks one `[Main]` card to take out and types the name of a card to put in.
2. The Connector writes a **new** `.dck` next to the original in Forge's commander deck folder:
   - File and `Name=`: `<original name> Rematch (<date>)`, e.g. `killriam - Elves Rematch (2026-02-15)`.
   - All other lines are copied unchanged, except that a card taken out completely is also removed from `CardsUnderTest=`. The removed line loses one copy (or is dropped). The new card is added as a bare `1 <Card Name>` line, with no set code or collector number, at the end of `[Main]`.
3. The player must close Forge first. The Connector then starts a **new** Forge process with the same arguments as the last launch, except `--deck`:

   ```
   gui --format commander --deck "killriam - Elves Rematch (2026-02-15)" \
       --deck2 "<opp 1>" [--deck3 ... --deck8] [--name1 ... --nameN] [--guarantee-cards-under-test]
   ```

The Connector treats Forge as having **failed to launch** if the process exits within 400 ms, and shows Forge's stderr to the player.

## Bug found 2026-11-29: a removed card under test is still dealt

> **Fixed in Forge `replay-Features` 2026-11-29 ("fix: lobby plays the deck as saved by the Deck Editor").**
> The main cause was different from the guess below. When a deck was already selected in the lobby, the lobby kept the copy from **before** the Deck Editor save, so the next game used the old deck, Kitten included. That also explains the 99 cards. In that fix the lobby now reloads the deck after an editor save, saving drops `CardsUnderTest` names that are no longer in the deck, and the guarantee reports a listed card the library doesn't hold instead of dealing it.

**Seen:** the player took Displacer Kitten out of `killriam - Federation Fleet (2026-11-29)` in Forge's **Deck Editor**, saved, and started a new game. Displacer Kitten was the first card of the opening hand.

**Deck file after the save** (Forge's own serializer, `|SET|[n]` lines):

```
[metadata]
Name=killriam - Federation Fleet (2026-11-29)
Deck Type=Constructed
CardsUnderTest=Displacer Kitten
NewCardsSinceLastRevision=Captain Jean-Luc Picard; Displacer Kitten; Raff Capashen, Ship's Mage
[Main]
...99 cards, no Displacer Kitten...
[Commander]
1 Jean-Luc Picard, Luminary|TRC|[3]
```

**Cause:** the Deck Editor keeps `CardsUnderTest=` after the card is removed. The opening-hand guarantee then deals every name listed there, whether or not that card is in `[Main]`. The screenshot also shows 7 cards in hand and 92 in library, so 99 cards. That means the Kitten seems to have taken the place of a real deck card rather than been added as a 100th card. Please check that.

**Expected:**
- The guarantee **only moves cards that are in the library into the hand**. It never creates a card. A listed name that isn't in `[Main]` is skipped, with a log line.
- When the Deck Editor removes the last copy of a card, it also removes that card from `CardsUnderTest=`, and drops the line when the list is empty. `NewCardsSinceLastRevision=` is only a marker and can stay as it is.

**Connector side, done:** "Rematch with a change" now removes the card it takes out from `CardsUnderTest=` (list separator `; `, as MaMo's export writes it). Decks edited in Forge's Deck Editor still need the fix above.

**Please also confirm:** does a "new game" started from inside Forge reuse `--guarantee-cards-under-test` from the original launch? The player started this game from Forge, not from the Connector.

## Expected behavior

### 1. A deck file written just before launch is found by `Name=`
- Forge reads the deck folder at startup, so the new file is there when `--deck` is resolved.
- `--deck` matches the `[metadata] Name=` value, as it does for every other launch.
- Seats keep the same order: `--deck2` is seat 2, `--deck3` is seat 3, and so on. The `--nameN` labels stay on the same seats as in the previous game.

**Please confirm:** a bare `1 Card Name` line without `|SET|number` is valid and resolves to a default printing.

### 2. An unknown card name fails loudly at launch

> **Fixed in Forge `replay-Features` 2026-12-06.** Both `gui --deck…` and `sim -d` check every deck named on the command line once the card database has loaded, before any window opens. For each card the database can't resolve, Forge prints `Unknown card in deck "<deck name>": "<card name>"` to stderr. It then exits with code **3**.
> **Timing:** the exit comes about 10–12 s after launch, because the card database has to load first. **Connector side, done (2026-12-06):** a launch still running after the 400 ms grace period is watched for 45 s. An error exit, or the `Unknown card in deck` line on stderr, is shown in the activity log and on the rematch card.
> **Scope:** the check covers every seat's deck, not just seat 1. Forge's card names are English only, so a non-English name also fails.
> **Also fixed:** names written as `Front // Back` (double-faced, adventure and battle cards, e.g. `Witch Enchanter // Witch-Blessed Meadow|MH3`) used to load as placeholders and were dropped silently. They now resolve by their front face. Lines starting with `//` in a deck are read as comments.
> **Item 1 confirmation:** a bare `1 Card Name` line is valid and resolves to a default printing (verified 2026-11-29 with Fellwar Stone).
> **Bug section question (new game started inside Forge):** the `--guarantee-cards-under-test` flag only ticks seat 1's checkbox once, at launch. After that the checkbox stays as the player left it for every new game started from the lobby. It unticks itself only when seat 1 switches to a deck without `CardsUnderTest=`.

**Original request:**

The player types the card name, and the Connector can't check it against Forge's card database. If a name doesn't match any card (a typo, a non-English name, an unreleased card), Forge should:

- **Exit non-zero quickly** (well under a second is ideal, a few seconds is fine), and
- **Print to stderr** something like `Unknown card in deck "<deck name>": "<card name>"`.

What must **not** happen: Forge quietly drops the line and starts a 99-card game, or opens the lobby with an "invalid deck" note the Connector can't see. Either way the player would think they're testing the new card when they aren't.

If failing fast at the CLI is hard to do, a stable one-line message in Forge's log that the Connector can read also works. Please tell us which you'll do.

### 3. Follow-up: rematch without closing Forge

> **Built 2026-12-06 (Forge `replay-Features` + Connector).** An open Forge listens on a loopback port and writes `<port> <token>` to `forge-gui-instance.txt` in the user's temp folder. A later `gui ...` launch hands its arguments to that Forge and exits. **Exit codes:**
> - **0** with `Forge handoff: the running Forge took over this launch` on stdout and stderr.
> - **2** deck not found.
> - **3** unknown card.
> - **4** the player chose "Keep playing", or Forge is in an online game.
>
> **What the open Forge does:**
> 1. Reloads the deck folders.
> 2. Checks the decks.
> 3. If a game is in progress, asks once ("Leave match" / "Keep playing"). A game the player leaves counts as a loss, with no win/lose screen and no achievements for it.
> 4. Sets up the lobby (format, seats, names, `--guarantee-cards-under-test`) and presses Start.
>
> A launch without `--deck` only brings Forge to the front. A file left by a crashed Forge is ignored, because no one answers on its port.
>
> **Connector side:**
> - Treats exit 0 with the `Forge handoff:` line as success. `already_running` is set and there is no new PID.
> - While a Forge is listening, waits up to 120 s for its answer, since the player may be deciding.
> - Enables "Start rematch" while such a Forge is open. With an older Forge it keeps the "close Forge first" rule.
>
> Verified with two real Forge processes, an in-process GUI harness (including a game waiting on a modal dialog), and `launch_forge_with_named_seats` against a real open Forge.

**Original request:**

Today the button stays disabled while Forge is running, because a running Forge doesn't see the new `.dck` and a second launch would start a second Forge. What we'd like:

- **Single-instance handoff:** when a second `gui ...` launch finds Forge already running, it passes its arguments to the running instance and exits 0. The running instance then:
  1. Reloads the deck folder from disk (at least the decks named in the arguments).
  2. Starts a new match with those seats and decks. If a match is still in progress, it asks the player before leaving it.
- Any way for the Connector to tell that the handoff happened (exit code, stdout line) is fine. We'll take whatever you prefer.

Until this exists, the Connector keeps the "close Forge first" rule. Nothing on our side depends on item 3.

## Test results 2026-11-29 (Forge 2.0.16-SNAPSHOT-11.29-0635, Connector v0.3.44)

| Check | Result |
|---|---|
| Item 1: a rematch deck written just before launch is found by `Name=` (sim `-d` and GUI `--deck`) | ✅ Pass. The GUI lobby shows the rematch deck in seat 1 with `--name1` applied, opponent in seat 2 |
| Item 1: a bare `1 Fellwar Stone` line (no set code) resolves | ✅ Pass. It's dealt in the opening hand with `-g 1` |
| Stale `CardsUnderTest=… Displacer Kitten` with no Kitten in the deck | ✅ Pass. `'Displacer Kitten' is listed under test but is not in the deck's library - skipped`, and the Kitten never enters the game |
| Item 2: unknown card `1 Notacard Xyz` | ❌ Failed on 2026-11-29: Forge printed `An unsupported card was requested: "Notacard Xyz" from "null"`, then played the game without the card (exit 0). **Fixed 2026-12-06:** Forge now exits with code 3 (see item 2) |
| Lobby replays the deck as saved after a Deck Editor save | Not tested here: it needs clicks in the GUI |

Connector side, found while testing: putting in a card the deck already has (e.g. a second Arcane Signet) was accepted. The rematch now refuses it, except for basic lands.

## Out of scope
- The rematch deck is a local test copy only. It's never uploaded as a deck revision. The next MaMo download of the original deck deletes it, because it shares the original's base name.
- Uploaded game logs for a rematch carry the rematch deck name. That name has no MaMo deck mapping yet, so the game isn't attributed to the MaMo deck. This is intended for now, since the deck differs by one card.

## Acceptance checks (Forge side)
0. A deck with `CardsUnderTest=Displacer Kitten` and no Displacer Kitten in `[Main]`, launched with `--guarantee-cards-under-test`, never deals the Kitten and keeps 99 main-deck cards. After removing a card under test in the Deck Editor and saving, the card is gone from `CardsUnderTest=`.
1. With a deck file written to the folder one second before launch, `--deck "<its Name=>"` seats it as player 1.
2. A deck containing `1 Notacard Xyz` makes Forge exit non-zero with the card name in stderr.
3. (Item 3) With Forge open on the main screen, a second `gui --deck ...` launch starts a match in the existing window and the second process exits 0.
