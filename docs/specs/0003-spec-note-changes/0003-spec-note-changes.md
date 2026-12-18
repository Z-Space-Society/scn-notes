# 0003 Spec: Note changes

Status: Draft, 2026-12-01 (Scott)

Related:

- [0001 Phase B](../0001-spec-phase-b/0001-spec-phase-b.md): `may_open`, MCP tools
- [0002 Attachment storage](../0002-spec-attachment-storage/0002-spec-attachment-storage.md): attachment folder entries

## Goal

An MCP client can ask what changed in a member's notes and who changed it, and
get an answer shaped like `git diff --stat -M`: one entry per note, with a
status (`added`, `modified`, `renamed`, `removed`), its path and earlier path,
the members who made the changes, characters added and removed, the versions
at either end, and optionally the diff itself.

One new tool, `changes_since`, answers it in one of two ways:

- **By time window:** what changed between `since` and `until`, by each
  device's clock, across a workspace, a folder, or everything the member has.
- **By version:** what changed in these notes and folders since these heads.

Both are general-purpose questions, so they belong in the relay rather than in
any one client.

## Non-goals

- **Relay receive time.** The relay records no time a change arrived and this
  spec adds none. Time windows use device clocks; see
  [Device clocks](#device-clocks).
- **Client state.** The relay keeps no cursor, no per-client record of what was
  last seen, and no notion of what is relevant to anyone. It answers questions.
- **Folder entries in the output.** Folders shape paths and statuses only;
  they never get an entry of their own.
- **Attachments.** Attachment folder entries (spec 0002) are ignored, as the
  walk ignores them today. Revisit once 0002 is agreed and implemented, with
  its open question 4 on whether `list_notes` lists attachments.
- **Content of a removed note.** A `removed` entry is a status and a path,
  taken only from the history of a folder the caller can open.
- **Changes to the sync path, the filter, `actor_members`, or the schema.**
- **A new HTTP route.** MCP only.

## Current state

- `note_history` lists one note's changes in groups, one per run of changes
  under one Automerge actor. Each group has the member's DID (or `unknown`),
  their `handle` where it could be verified, `"you": true` on the caller's own
  changes, `"via": "mcp"` on changes made through the MCP tools, the device's
  time, and characters added and removed. With `version`, and with `version`
  and `compare_to`, it returns old text and diffs. Each takes a single change
  hash.
- No tool returns a document's ID or heads. Tools take and return paths only.
- Each note and each folder is its own Automerge document with its own
  history. Unlike a git commit, no one version covers a whole workspace: a
  note's heads say nothing about the folders it sits in.
- A change carries only its device's clock. The relay stores changes byte for
  byte and cannot add a time to one without changing its hash.

## Decisions

| Date | Decision | Who | Where |
|---|---|---|---|
| 2026-11-14 | No relay receive time; time windows use device clocks and the limitation is documented. | Scott | this spec |
| 2026-11-14 | Offer a version form, by heads, beside the time window, so a caller can ask for exact changes independent of any clock. | Scott | this spec |
| 2026-11-14 | Nothing in the spec describes how any client uses the tools. | Scott | this spec |
| 2026-11-15 | Output follows `git diff --stat -M`: per-note entries with a status, no folder entries. Renames are exact, from document IDs. | Scott | this spec |
| 2026-11-15 | Tools take a document `id` wherever they take a `path`; `changes_since` takes a batch of up to 200 documents. | Scott | this spec |
| 2026-11-15 | Limits: 50 entries by default and 200 at most; an inline diff is cut at 20,000 characters. | Scott | this spec |
| 2026-12-01 | `members` names each member as `note_history` does: DID, verified handle, `you`, `via`. | Scott | this spec |
| 2026-12-01 | One tool, `changes_since`, takes either a time or versions; the two forms share one response shape. | Scott | this spec |
| 2026-12-01 | Attachments are out of scope until spec 0002 is agreed and implemented. | Scott | this spec |

## Versions

A version is a set of heads: one or more change hashes, as hex. A document
with concurrent, unmerged edits has more than one head. Heads are always
passed and returned as a list, even when there is one.

`note_history` accepts a list of heads for `version` and `compare_to`, in
addition to the single change id it takes today. A single id keeps its current
meaning.

When a caller passes versions, the answer depends only on the change graph.
Device clocks play no part.

## Tools

- **`list_notes`**, additive: with `versions: true`, each note and folder entry
  also carries its document `id` and current `heads`. Workspaces carry their
  root folder's. Without it, the response is unchanged.
- **`changes_since`**, new: what changed since a time or since a version. It
  takes exactly one of:
  - **`since`** (RFC 3339), with `until` (optional, defaults to now) and
    `path` (optional, a workspace or folder as `search_notes` takes it;
    everything the caller has when left out). Changes by device time.
  - **`documents`**: up to 200 of `{path | id, from, to?}`, each naming a note
    or folder by path or document ID, with `from` as heads and `to`
    defaulting to current. Changes between the two versions.

  Both, or neither, is refused. `include_diff` (optional, default false) and
  `limit` (optional) apply to either form.

`changes_since` and `note_history` take a document `id` wherever they take a
`path`, so a caller holding an ID can follow a note after a rename or move.

### Response

```json
{
  "since": "2026-11-30T15:00:00Z",
  "until": "2026-12-01T15:00:00Z",
  "times": "as each device's clock reported them",
  "entries": [ ... ],
  "more": false
}
```

`entries` and `more` are always present. `since`, `until` and `times` are
present only for the `since` form; `until` is the time actually used when the
caller left it out.

### Authorization

Every document `changes_since` reads is checked with `Authz::may_open`. An ID
the caller may not open is refused exactly as an ID that does not exist. A folder
entry for a note its workspace does not admit is never reported, as
`list_notes` does not list it. A `removed` status comes only from the history
of a folder the caller can open, never from looking up the note.

### Entry shape

Each entry in `entries` is one note:

```json
{
  "status": "renamed",
  "path": "Workspaces/Garden/2026/plan.md",
  "from_path": "Workspaces/Garden/plan.md",
  "id": "<document id>",
  "members": [
    { "did": "did:plc:...", "handle": "alice.example.com", "you": true },
    { "did": "did:plc:...", "via": "mcp" },
    { "did": "unknown" }
  ],
  "changes": 14,
  "added": 120,
  "removed": 8,
  "from": ["<head>"],
  "to": ["<head>"],
  "device_time": { "from": "...", "to": "..." },
  "diff": [{ "line": 3, "removed": "dig", "added": "rake" }]
}
```

- `added`: the note was in no folder in scope at the start and is at the end.
  Its counts and diff are its whole text at `to`, as git shows a new file.
- `modified`: same path at both ends, with changes in range.
- `renamed`: a different path at the end, whether by a new name, a new folder,
  or a folder above it being renamed or moved. `from_path` is the old path.
  Text changes in range are on the same entry, as git does.
- `removed`: in a folder in scope at the start and in none at the end. `path`
  is its path at the start. It carries no counts, members, or diff.

`members` has one object per member and way of editing, with the fields
`note_history` gives a group: `did` (or `"unknown"`), `handle` where it could
be verified, `"you": true` for the caller, and `"via": "mcp"` for changes made
through the MCP tools. A member who edited both from a device and over MCP in
range appears twice. Handles are looked up once per response.

`diff` is present only with `include_diff`, uses `note_history`'s hunk shape,
and is cut at 20,000 characters with `truncated: true`. `from_path` is present
only on `renamed`.

### Where paths come from

A note's path at either end is found by walking from its workspace root
through the folders as they stood at that end.

- **`since` form**: each folder as of `since`, and as of `until`, chosen by
  device time the same way the note's own ends are.
- **`documents` form**: each folder at the heads the batch gives for it, and at
  its current version where the batch gives none. A folder in the batch
  reports nothing itself; it supplies the paths and finds the notes added to
  or removed from it. Notes the batch does not name but a batch folder gained
  or lost get entries too. A note whose folders are not in the batch is
  reported at its current path as `modified`; it cannot be `renamed` or
  `removed`.

In a `documents` batch, a document that cannot be found, may not be
opened, or has a bad `from` gets an `error` entry naming how to get current
heads; the rest still answer.

### Device clocks

A change is in a window when its device time is in `[since, until)`. A change
with no timestamp is never in a window. A document's version at `since` is the
heads of its changes stamped before `since`, together with the changes those
were built on; at `until`, the same. For a note, the diff and counts are those
between the two; `members` and `changes` count only changes in the window. A
note gets an entry when it has changes in the window or its status is other
than `modified`.

A device whose clock is wrong, or that was offline, has its changes placed and
dated by that clock: an edit made offline and synced later can fall outside
every window that contains its arrival. The `documents` form is unaffected. The
README states this limitation beside the tool.

### Edge cases

- Renames are exact, from document IDs, never inferred from content.
- A folder renamed or moved reports every note under it as `renamed`.
- A note linked from two folders is reported once, at the path the walk
  reaches first, as `search_notes` does. It is `removed` only when no folder
  in scope links it at the end.
- A note that left the scope for a workspace or folder outside it is
  `removed`; one that arrived from outside is `added`.
- A session that spans `since` contributes only its changes inside the window.
- Entries come newest first by latest device time, with `more` when there
  are others beyond `limit`.

## Module layout

| Path | Holds |
|---|---|
| `src/mcp/history.rs` | Heads, changes between two versions, a document as of a device time. |
| `src/mcp/notes.rs` | The scope walk, shared with `search_notes`, paths at an earlier version, and lookup by document ID. |
| `src/mcp/tools.rs` | The tools, their parameter docs, and the `members` shape shared with `note_history`. |
| `README.md` | The MCP tools table and a section on changes and versions, with the device-clock limitation. |

## Test plan

Integration tests, with the `Relay` helper and `#[sqlx::test]`:

- [ ] AC-1: WHEN `list_notes` is called with `versions: true`, THEN each entry
  carries its document id and current heads, and a later edit changes those
  heads.
- [ ] AC-2: WHEN two clients edit a note concurrently and neither has merged,
  THEN its heads list has two hashes, and `changes_since` from the earlier
  heads includes both clients' changes.
- [ ] AC-3: WHEN `changes_since` is called with `since`, THEN it lists only
  notes with a change whose device time is in the window or a status other
  than `modified`, and each entry's `members` names the members whose changes
  are in it, with `you` on the caller and `via: "mcp"` on MCP edits.
- [ ] AC-4: WHEN a change carries a device time before `since`, THEN it is not
  in `changes_since` with `since` even if it reached the relay inside the
  window.
- [ ] AC-5: WHEN `include_diff` is set, THEN each note entry carries the hunks
  between its `from` and `to`, and passing those heads to `note_history`'s
  `version` and `compare_to` returns the same hunks.
- [ ] AC-6: WHEN a note is created in range, THEN it is `added` and its diff
  is its whole text.
- [ ] AC-7: WHEN a note is renamed, moved to another folder, or a folder above
  it is renamed in range, THEN it is `renamed` with `from_path` its old path,
  and text changes in range are on the same entry.
- [ ] AC-8: WHEN a note is unlinked from every folder in scope in range, THEN
  it is `removed` at its old path, with no counts, members, or diff.
- [ ] AC-9: WHEN a folder the caller can open gains or loses an entry for a
  note its workspace does not admit, THEN `changes_since` does not report
  that note in either form.
- [ ] AC-10: WHEN `documents` includes a folder's heads, THEN notes that
  folder gained, lost, or renamed get `added`, `removed`, or `renamed`
  entries, including notes the batch did not name.
- [ ] AC-11: WHEN `documents` names a note but none of its folders, THEN the
  note is reported at its current path as `modified`.
- [ ] AC-12: WHEN `from` names a hash the document does not contain, THEN that
  document's entry is an error naming how to get current heads, and the other
  documents in the batch still answer.
- [ ] AC-13: WHEN `note_history` is given a single change id, THEN it answers
  as it does today.
- [ ] AC-14: WHEN a note is renamed or moved after a caller learned its id,
  THEN `changes_since` and `note_history` by that id still answer, with the
  note's current path.
- [ ] AC-15: WHEN a caller passes the id of a document they may not open, THEN
  the answer is the same as for an id that does not exist.
- [ ] AC-16: WHEN more notes changed in a window than `limit`, THEN
  `changes_since` returns the newest `limit` and `more: true`.
- [ ] AC-17: WHEN a member edits a note from a device and over MCP in range,
  THEN `members` has an entry for each, one with `via: "mcp"`.
- [ ] AC-18: WHEN `changes_since` is given both `since` and `documents`, or
  neither, THEN it is refused and nothing is read.

AC-9 and AC-15 are the negative cases for `may_open` and admission; each needs
a second member or workspace that must see nothing.

## Rollout

1. Agree this spec in a PR. The status line becomes `Agreed` with the date and
   reviewers.
2. Relay: heads in `list_notes`, ids and heads in `note_history`, then
   `changes_since` with `documents`, then with `since`, with tests. Every
   change is additive; the tool list gains one tool and no existing output
   changes.
3. Update `README.md` in the same PR that first serves the tools.

There is no schema change and nothing to roll back beyond the release.

## Open questions

1. **Reviewers.** Who besides the author agrees this spec?
