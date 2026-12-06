# Forge: replaying a real table game ("lenient table replay")

Status: **open**, requested 2026-12-06. For the Forge fork `killriam/forge`, branch `replay-Features`.

## What MaMo wants to do

Some games are played at a real table and logged on phones or paper. These are protocol games:
each seat logs its opening hand, its draws, its land drops and its spells, by own turn. There is
no combat, no targets and no life totals.

A slot simulation asks: "this game, but with card X in place of card Y". MaMo turns the logged
game into a Forge replay JSON. The deck under test is P1, and the seats keep the table order.
Forge then runs:

```
sim -D <dir> -d <variant P1> <P2> ... <Pn> -n 1 -f commander -fp <first seat> -ss <seed>
    -r <table>.json -swap "<slot card>=<candidate>" -branch draw -bs <seed>
```

Every seat replays its logged draws and plays until P1 draws the swapped card. From there the AI
plays all seats. MaMo plays several continuations per candidate, one `-ss`/`-bs` pair per game
index, the same pairs for every candidate.

## Already works (checked 2026-12-06 with build `12.01-1936`, no change needed)

- `-r` + `-swap` + `-branch draw` + `-bs` on a converted table game with 5 seats: `BRANCH turn=12`
  at P1's own turn 3, exactly where MaMo put the swapped card into P1's draws. The candidate was
  drawn there and cast later by the AI.
- Before the branch, three runs were identical.
- **Determinism:** with `-ss 42 -bs 12345`, two runs gave identical games from start to end.
  With `-bs` alone they split 13 turns after the branch: the first draw beyond a seat's recorded
  draws comes from the start shuffle, which only `-ss` seeds. MaMo always passes both, so no
  change is needed.
- `meta.branch` and `NEVER_CAST` are written as described.

## Problem: logged plays that can't be made are dropped, so the table before the branch isn't the real one

In the test game, 7 of the logged plays before the branch printed `REPLAY_DIVERGED` and were
dropped:

| Turn | Seat | Card | Why Forge could not play it |
| ---- | ---- | ---- | ---- |
| 1 | P5 | The Ozolith | The land played before it, Radiant Summit, enters tapped (fewer than two basics): no mana |
| 2 | P1 | Hallowed Fountain | Logged as a second land in that turn (with Perilous Landscape): the land drop was used |
| 9 | P3 | Cabaretti Courtyard, Riveteers Overlook | Put onto the battlefield by Burgeoning during opponents' turns; the table logged them in its own turn |
| 10 | P4 | Qo'noS Quartermaster | Radiant Summit entered tapped again: not enough mana |
| 11 | P5 | Darksteel Citadel, Golem Foundry | The citadel was a misread name on the paper sheet (not in hand); the Foundry then lacked mana |

A real table makes such plays: effects put lands into play, players misplay rules, logs are late
or slightly wrong. MaMo already fixes what it can in the file (see the last section). But each
dropped play changes the board from that turn on, and the branch then starts from a table that
never existed (here 16 permanents; the real table had more).

## Requested change

### 1. `-replay-lenient`: put a logged permanent onto the battlefield when it can't be played

This applies only in `-r` mode, before the branch (or for the whole replay without `-branch`).
When the strict replay would drop a forced play as diverged:

- **A permanent card** (land, artifact, creature, enchantment, planeswalker, battle) is moved to
  the battlefield under its owner's control, from where it is: hand first, then library, then
  command zone. It is not cast, no mana is paid, and the land drop is not used. Replacement and
  enter-the-battlefield effects apply as for any card put onto the battlefield (so Radiant Summit
  still enters tapped). Cast triggers don't fire.
- **An instant or sorcery** stays dropped, as today.
- **A card the seat doesn't own at all** (a misread name) stays dropped, but prints a different
  line, so MaMo can tell a bad log apart from a rules problem.
- Do it when the strict replay gives up on the play, at the same point it now prints
  `REPLAY_DIVERGED`, i.e. in the logged turn.

Output lines (one per play, replacing `REPLAY_DIVERGED` for these cases):

```
REPLAY_FORCED turn=<n> player=<Pk> card=<name>
REPLAY_DIVERGED turn=<n> player=<Pk> card=<name>        (instant/sorcery, as today)
REPLAY_NOT_IN_DECK turn=<n> player=<Pk> card=<name>
```

### 2. Counts in `meta.branch`

Next to `diverged_before`, add `forced_before` and `not_in_deck_before`, each a list of
`{turn, player, card}`. MaMo shows them as "how close the replay stayed to the real game".

### 3. Capability

Add `replay-lenient` to `SIM_CAPABILITIES`, so the Connector can check for it before it uses the
flag.

## Acceptance

- A test like `ReplaySwapBranchTest`, on a synthetic replay:
  - P1 logs two land drops in one own turn. With `-replay-lenient` both lands are on the
    battlefield after that turn, and `REPLAY_FORCED` names the second one.
  - A logged artifact with too little mana is on the battlefield untapped, and the mana stays
    unspent.
  - A logged land that enters tapped by its own text enters tapped.
  - A logged instant without mana prints `REPLAY_DIVERGED`, as today.
  - A logged card that isn't in P1's deck prints `REPLAY_NOT_IN_DECK`.
  - Without `-replay-lenient`, the output stays exactly as it is now.
- `meta.branch.forced_before` lists the forced plays.
- With `-ss` and `-bs`, two runs with `-replay-lenient` still give identical games.

## Not needed from Forge (MaMo handles it in the replay file)

- Unclear readings ("Blood Crypt (?)"): MaMo strips the marker.
- Opening hands: written as the first `DRAW` events of each seat. A seat that logged no hand gets
  one rebuilt from cards it played without a logged draw.
- Seats: renumbered so the deck under test is P1, in table order; `-fp` names the first seat.
- **A slot card that was never drawn in the real game:** MaMo inserts it as a `DRAW` in the own
  turn the user picks, preferably a turn with no logged draw. `-swap` and `-branch draw` then work
  as they do now.

## Later, only if it shows up in real logs

- **Mulligans:** no table game has logged one yet. The table only knows the kept hand, not the
  cards put on the bottom.
- **Parallel runs:** still open from the earlier request. Replay files are named by the second,
  so two parallel games that end in the same second write the same file (ask for `-rf <path>` or
  milliseconds+pid in the name). The Connector retries such games for now.
