# scn-notes

The service behind SCN Notes on the Shared Computer Network: an Automerge
sync relay and an MCP server over the same documents. It speaks the
automerge-repo WebSocket protocol, so a standard `@automerge/automerge-repo`
client connects to it with nothing changed but a token in the URL, and it
persists documents to Postgres. It also serves those documents to MCP clients.

Built on [`samod`](https://crates.io/crates/samod), the Rust automerge-repo
implementation. A single static binary under systemd: no Node runtime, no
container.

## Architecture

Members' devices sync Automerge documents through the relay; MCP clients act as
the same member over the same documents. Corliss is the only source of identity
and group membership: it issues short-lived tokens, and the relay checks every
document access against the workspace the document belongs to.

```mermaid
flowchart TB
    subgraph clients["Member devices"]
        obs["Obsidian<br/>SCN Sync plugin"]
        mcpcli["MCP client<br/>(Claude, Claude Code, …)"]
        synccli["automerge-repo clients"]
    end

    corliss["Corliss<br/>OIDC issuer · membership · groups"]
    proxy["Reverse proxy<br/>TLS · routing<br/>no query strings in logs"]

    subgraph relay["scn-notes — one Rust binary"]
        direction TB
        subgraph listeners["Three listeners"]
            notes_l["notes. :7032<br/>/v1/sync · /v1/workspaces<br/>/v1/documents/{id}/actors<br/>/v1/workspaces/{root}/attachments<br/>/mcp · /.well-known/*"]
            sync_l["sync. :7030 (legacy)<br/>/ · /sync websockets<br/>/vaults · /internal/*"]
            mcp_l["mcp. :7031 (legacy)<br/>MCP at its path"]
        end
        verifier["CorlissVerifier<br/>RS256 · JWKS cache"]
        filter["Transport filter<br/>may_open every frame<br/>closes at token exp"]
        authz["Authz<br/>may_open · workspaces<br/>doc_creators · actor_members"]
        reach["Reachability index<br/>(memory, from folder docs)"]
        mcpsvc["MCP service (rmcp)<br/>note tools"]
        repo["samod Repo<br/>automerge-repo protocol"]
        store["PostgresStorage"]
    end

    db[("Postgres<br/>storage · workspaces<br/>doc_creators · actor_members")]

    clients -- "sync: JWT in ?access_token=<br/>MCP: Bearer JWT" --> proxy
    corliss -. "OIDC sign-in<br/>issues 15-minute JWT" .-> clients
    corliss -- "service token<br/>/internal/workspaces" --> sync_l

    proxy --> notes_l
    proxy --> sync_l
    proxy --> mcp_l

    notes_l --> verifier
    sync_l --> verifier
    mcp_l --> verifier
    verifier --> filter
    verifier --> mcpsvc
    filter --> authz
    filter --> repo
    mcpsvc --> authz
    authz --> repo
    reach -. "walks folder documents" .-> repo
    repo --> store
    store --> db
```

- **Sync** carries Automerge changes. The filter decides per frame whether the
  connection's member may open the document it names, records who created a
  document first, and closes the socket when the token expires.
- **Authorization** is derived from the folder documents in a workspace and
  the `doc_creators` record. A folder entry is not enough: the workspace's owner
  (or a member of its group) must have created the document.
- **MCP** is the same repo behind a second listener, acting as the member in the
  token. Tools read and edit the same documents, so an MCP edit reaches every
  connected device through normal sync.

Each listener's routes, and the two rules the proxy in front has to keep, are
under [Endpoints](#endpoints).

## Status: Phase B

Every connection is authenticated as an SCN member and can open only that
member's Private workspace and the shared workspaces of their groups.

- **Sign-in is Corliss's.** The relay accepts access tokens issued by
  [Corliss](https://github.com/Z-Space-Society/Corliss), the network's OAuth
  provider, and resolves each to the member's DID. Corliss re-checks
  membership every time it issues one and they last 15 minutes, so access
  stops within one token lifetime of leaving the network.
- **A workspace belongs to one member or one group.** A workspace is a tree
  of folder and note documents under a root. A member's Private workspace
  opens to them alone. A shared workspace opens to every member whose token
  names its group. Groups are Corliss's (it calls them workspaces): it puts
  the member's group IDs in each token it issues, so the relay holds no
  roster, and leaving a group takes effect within one token lifetime.
- **MCP is built in.** A second listener serves the member's notes to an MCP
  client, acting as that member, from the same documents sync uses.
- **Each change is traced to a member.** Automerge stamps every change with a
  random actor ID, and the JS client picks a new one each time it opens a
  note, so an actor is one note on one device for one session. The relay
  records which member each actor belongs to when its first new change
  arrives on that member's connection. A change under an actor another member
  owns is dropped. MCP edits are written under an actor of the member's own.
  History stored before v0.6.0 is mapped once at startup: a note's first
  change goes to whoever created it, and every change in a Private workspace
  to its owner.

What this does not do:

- **It does not unshare the past.** A former member, of the network or of a
  group, keeps whatever their devices already hold.
- **It does not delete attachments yet.** No route removes one, and stored
  bytes stay until unreferenced cleanup ships.
- **It is not live co-editing.** Members' edits merge as they sync, the same
  way one member's devices do. Two people rewriting one sentence at once get
  both sets of characters interleaved.
- **It is not end-to-end encrypted.** The relay, and so its operators, can
  read every note. Notes sit in plaintext in Postgres.
- **It cannot name every past author.** Edits made before v0.6.0 to shared
  notes, other than each note's first change, stay unknown. Before v0.6.0 an
  MCP edit was written under the relay's actor for that note until the next
  restart, so when MCP created a note, other members' MCP edits to it in
  that time are traced to its creator. A note moved into a Private workspace
  from a shared one has its other members' earlier edits traced to the owner.

The design is in [`docs/specs/0001-spec-phase-b`](docs/specs/0001-spec-phase-b/0001-spec-phase-b.md).
Before v0.7.0 a workspace was called a vault; the spec keeps the old word.

## Configuration

All settings come from the environment; systemd loads them from an
`EnvironmentFile` written by Ansible.

| Variable | Default | Notes |
| --- | --- | --- |
| `SCN_NOTES_DATABASE_URL` | *required* | No in-memory fallback: a relay that silently ran on memory would look healthy until its first restart. |
| `SCN_NOTES_BIND` | `0.0.0.0:7030` | Sync and the workspace endpoints. Bind a wildcard. Binding a literal container address loses a cold-boot race with `systemd-networkd` and comes up loopback-only. |
| `SCN_NOTES_REQUIRE_AUTH` | `true` | Defaults on, so the safe posture is the one you get by forgetting. See "Running without auth". |
| `SCN_NOTES_OIDC_ISSUER` | *required with auth* | The `iss` every token must carry: Corliss's public URL, no trailing slash. |
| `SCN_NOTES_OIDC_JWKS_URL` | *required with auth* | Where to fetch Corliss's signing keys. Use its internal address. |
| `SCN_NOTES_SYNC_AUDIENCE` | *required with auth* | The `aud` a sync token must carry: the public sync URL, spelled exactly as Corliss's `OIDC_RESOURCES` spells it. |
| `SCN_NOTES_MCP_AUDIENCE` | *required with auth* | The `aud` an MCP token must carry: the public MCP URL, in lowercase with no trailing slash and no default port. Also the only `Host` the MCP service answers to, and its path is where the service is mounted. |
| `SCN_NOTES_MCP_BIND` | `0.0.0.0:7031` | The MCP listener. |
| `SCN_NOTES_PUBLIC_URL` | *required with auth* | The public URL of the `notes.` host: an origin with no path and no trailing slash, such as `https://notes.example.org`. A plugin's token there carries it as `aud`, and an MCP client's carries it with `/mcp` after it. The relay refuses to start on anything with a path or a trailing slash. |
| `SCN_NOTES_PUBLIC_BIND` | `0.0.0.0:7032` | The `notes.` listener. |
| `SCN_NOTES_ATTACHMENTS_ENABLED` | `false` | Serves the [attachment](#attachments) routes. Off, they are a `404` and any stored rows stay. |
| `SCN_NOTES_ATTACHMENT_MAX_BYTES` | `52428800` (50 MiB) | Per file. `0` refuses every upload; downloads still work. |
| `SCN_NOTES_ATTACHMENT_WORKSPACE_QUOTA_BYTES` | `2147483648` (2 GiB) | The sum of a workspace's attachment sizes. |
| `SCN_NOTES_SERVICE_TOKEN` | *required with auth* | The shared credential Corliss presents on `/internal/`. |
| `RUST_LOG` | `scn_notes=info,samod=info` | Standard `tracing` filter. |

With auth on and any of the required settings missing or blank, the relay
refuses to start and names the one it wants. An attachment cap that is not a
whole number of bytes refuses startup too.

- **The audiences must match Corliss character for character.** A token
  whose `aud` differs by a trailing slash is refused, and the only symptom is
  a `401`. Define each URL once in the deployment and render it to both
  services.
- **The JWKS is cached.** It is fetched at startup and again when a token
  names a key the relay has not seen, at most every 30 seconds. If Corliss is
  down when the relay starts, the relay starts anyway and refuses every token
  until a fetch succeeds.

### Running without auth

`SCN_NOTES_REQUIRE_AUTH=false` runs the relay with no verifier and no
filter: any peer that can reach the port can sync any document it holds. It is
for local work and is only sound where the service has no route in. The MCP
service is not started in this mode, because there is no member for it to act
as.

## Endpoints

Three listeners while the old hosts are still served. From v0.7.0 members'
clients use the `notes.` listener; the sync and MCP listeners serve the old
`sync.` and `mcp.` hosts until they retire
([#19](https://github.com/Z-Space-Society/scn-notes/issues/19)). After that the
sync listener serves `/internal/` and `/health` only, with no public route.

On the `notes.` listener (`PUBLIC_BIND`), everything a member's clients reach:

| Path | Caller | Purpose |
| --- | --- | --- |
| `POST /mcp` | MCP client | MCP over Streamable HTTP. `Authorization: Bearer` with a token whose `aud` is `PUBLIC_URL/mcp`. Not versioned in the path: MCP agrees its protocol version when a client connects, and clients read the tool list each session. |
| `GET /v1/sync` | plugin | WebSocket upgrade; the automerge-repo sync protocol. The token rides in the query, `?access_token=`, with `PUBLIC_URL` as its `aud`. |
| `GET /v1/workspaces` | plugin | The caller's workspaces, as `{"workspaces", "root_folders"}`. Makes the Private workspace if they have none yet. `Authorization: Bearer` with the same token as `/v1/sync`. |
| `POST /v1/documents/{id}/actors` | plugin | The member behind each actor in a document (see [Actors](#actors)). `Authorization: Bearer` with the same token as `/v1/sync`. |
| `POST /v1/workspaces/{root_doc_id}/attachments` | plugin | Upload a file (see [Attachments](#attachments)). Same token as `/v1/sync`. Served only with `ATTACHMENTS_ENABLED`. |
| `GET`, `HEAD /v1/workspaces/{root_doc_id}/attachments/{sha256}` | plugin | Download a file, or check it is there. Same token and flag. |
| `GET /.well-known/oauth-protected-resource` | anyone | The plugin's resource: `resource` is `PUBLIC_URL`, `authorization_servers` is the issuer. A plugin given only the notes URL finds Corliss here. |
| `GET /.well-known/oauth-protected-resource/mcp` | anyone | The MCP resource: `resource` is `PUBLIC_URL/mcp`. A refused MCP request points here. |
| `GET /health` | anyone | Liveness, as on the sync listener. |

- **The base URL and the audiences are never versioned.** The plugin adds the
  API version it was built for. Inside `/v1/` changes only add things; a
  breaking change is `/v2/`, served beside `/v1/`, never a change to `/v1/`.
- **Browser apps get CORS at two levels, and only two.** The plugin's
  resource document (`/.well-known/oauth-protected-resource`) sends
  `Access-Control-Allow-Origin: *`: it is public and holds nothing about any
  member. Everything under `/v1/` answers a page on loopback
  (`http://127.0.0.1`, `localhost` or `[::1]`, any port) or on any `https`
  origin, naming the origin, including the preflight. The bearer token is the
  access control, not CORS: a member's app may be hosted anywhere. Any other
  origin (plain `http` elsewhere, `null`, anything with a path) gets no CORS
  headers, nothing sends `Access-Control-Allow-Credentials`, and a loopback
  host is compared as written, so a name that merely resolves to 127.0.0.1 is
  refused. The
  `/v1/sync` WebSocket does not check `Origin`: CORS does not cover a
  WebSocket, and its only credential is the token in the query, which a page
  on another origin does not have.
- **`/` is left free**, for pages if the service ever has any.
- **Nothing else answers here.** Any other path is a `404`, including the old
  host's `/` websocket and `/vaults`, and `/internal/` is not served on this
  listener at all, so the proxy can route the whole host.

On the sync listener (`BIND`):

| Path | Caller | Purpose |
| --- | --- | --- |
| `GET /` | sync client | WebSocket upgrade; the automerge-repo sync protocol. **This is the one clients use**: `WebSocketClientAdapter` connects to exactly the URL it is given and appends no path, so clients are configured with a bare `wss://host`. |
| `GET /sync` | sync client | The same handler, for a client configured with an explicit path. |
| `GET /vaults` | member | The caller's workspaces, in the shape before v0.7.0 (see below). Makes the Private workspace if they have none yet. `Authorization: Bearer` with a sync token. |
| `GET /internal/workspaces?did=&groups=` | Corliss | A member's Private workspace, plus the workspaces of the comma-separated group IDs. Makes the Private workspace if they have none yet. `Authorization: Bearer` with the service token. |
| `PUT /internal/workspaces` | Corliss | A group's workspace: `{"did", "group_id", "name"}`, `did` being the member asking. Made if the group has none, and given `name` either way, so the same call serves the group's page, its creation and its rename. Returns `200` and the workspace. |
| `GET /internal/workspaces/all` | Corliss | Every workspace with the DID that made it, and per creator the documents no workspace reaches. For Corliss's admin view. Takes no parameters. `Authorization: Bearer` with the service token. |
| `GET /internal/vaults?did=&workspaces=`, `PUT /internal/vaults/workspace`, `GET /internal/vaults/all` | Corliss before v0.7.0 | The three above, in the shape before v0.7.0. |
| `GET /.well-known/oauth-protected-resource` | anyone | Which authorization server issues sync tokens: `resource` is `SYNC_AUDIENCE`, `authorization_servers` is the issuer. A sync client given only the sync URL finds Corliss here. Not served with auth off. |
| `GET /health` | anyone | Liveness and the current auth mode. Does not touch Postgres, so a database blip cannot get the relay restarted out from under live connections. |

On the MCP listener (`MCP_BIND`):

| Path | Purpose |
| --- | --- |
| `POST <MCP path>` | MCP over Streamable HTTP. `Authorization: Bearer` with an MCP token. |
| `GET /.well-known/oauth-protected-resource<MCP path>` | Which authorization server issues tokens for this resource. Unauthenticated; it is how an MCP client finds Corliss. |

Things the proxy in front has to get right:

- **Do not route `/internal/` on the `sync.` host.** Those endpoints are for
  Corliss on the internal network. The service token is the only thing
  guarding them. The `notes.` listener does not serve them.
- **Do not log query strings on either sync route.** A browser or phone
  websocket cannot send an `Authorization` header, so a sync client connects
  to `wss://host/?access_token=<token>`, or `/v1/sync?access_token=` on the
  `notes.` host. The relay never logs it.

### Sync

A connection with no token, or an expired or wrong-audience one, gets `401`
before the upgrade. Once connected:

- A request for a document the member may not open is answered with
  `doc-unavailable`, the same answer a document that does not exist gets.
- A request from a group member for a document someone else has just
  linked into a shared workspace waits up to 3 seconds for the relay to admit
  it, rather than being refused while the relay catches up. A refusal would
  stick until the client reconnected.
- The relay never offers a document unasked. A client requests the documents
  its folder documents list, on every connection.
- The connection is closed with code `1008` and reason `token expired` when
  its token's `exp` passes. The client reconnects with a fresh token.

### Actors

The plugin reads a note's history from its own copy, where each change names
only an actor ID. `POST /v1/documents/{id}/actors`, with `{id}` the document
ID and a body of `{"actors": ["<actor hex>", ...]}` (at most 1000), answers:

```json
{ "actors": { "<actor hex>": { "did": "did:plc:...", "handle": "alice.example.com" } } }
```

- Every actor asked about is in the answer. `did` is `null` when the relay
  does not know whose it is, which is most edits to shared-workspace notes
  from before v0.6.0, and also for an actor that made no change in this
  document, so a caller learns nothing about documents they cannot open.
- A document the caller may not open is a `404`, the same as one that does
  not exist. A bad actor ID or too many is a `400`.
- `handle` is present only when it could be verified (see
  [Handles](#handles)). Without it, show the DID.
- Each actor is an object so that more about the member can be added within
  `/v1/`.

### Handles

History and the actors endpoint name a member by their handle beside their
DID. The relay reads the handle the member's DID document claims, from
plc.directory for `did:plc:` or from the host for `did:web:`, and shows it
only if the handle points back: its `_atproto.<handle>` TXT record, or else
`https://<handle>/.well-known/atproto-did`, names the same DID. A DID
document can claim anyone's handle, so an unverified one is never shown.

- These are outbound requests from the relay: HTTPS to plc.directory, to
  `did:web` hosts and to handle domains, and DNS through the system resolver.
- All the DIDs in one answer are looked up at once, within about 3 seconds.
  A DID that fails or runs out of time is shown without a handle; the answer
  is never refused for it.
- Answers are kept in memory, a handle for an hour and a miss for five
  minutes, and nothing is written to Postgres.

### Workspaces

A workspace is one JSON object:

```json
{
  "root_doc_id": "<document ID>",
  "url": "automerge:<document ID>",
  "name": "<the group's name, or null for a member's Private workspace>",
  "group_id": "<group ID, or null for a member's Private workspace>",
  "path": "<Private, or Workspaces/<name>>",
  "created_at": "<RFC 3339 timestamp>",
  "last_change_at": "<RFC 3339 timestamp, or null>",
  "note_count": "<integer, or null>",
  "bytes": "<integer, or null>",
  "attachment_bytes": "<integer, or null>",
  "attachment_count": "<integer, or null>"
}
```

`note_count` and `bytes` are null until the relay has walked the workspace
since it started, and `bytes` is filled in by the listing endpoints only:
the MCP tools list workspaces on every call and do not pay for the query. It
is the bytes the workspace's documents take in storage, which is their
Automerge history. It grows with every edit and reads larger than the notes
as files. `attachment_bytes` and `attachment_count` are the workspace's
attachments, the figure its quota checks, kept apart from `bytes`; they too
are filled in by the listing endpoints only.

Listings return `{"workspaces": [...], "root_folders": ["Private",
"Workspaces"]}`, oldest first. `root_folders` names the folders workspaces sit
under, even when the member has none in one, so a client can show the folder
without spelling the word. Errors on the internal endpoints are
`{"error": "<code>"}`: `400` with `invalid_did`, `invalid_name` or
`invalid_group`. A member has one Private workspace, which has no name. A
group has one workspace, named 1 to 100 characters.

**The shape before v0.7.0**, still served on `GET /vaults` for plugins up to
1.2.x and on `/internal/vaults` for the Corliss before the rename: the listing
is `{"vaults": [...], "folders": [...]}`, each entry names its group as
`workspace` instead of `group_id`, the internal calls take `workspaces=` and
`"workspace"`, and a bad group ID is `invalid_workspace`. These go when `sync.`
retires ([#19](https://github.com/Z-Space-Society/scn-notes/issues/19)).

`path` is `Private` for a member's Private workspace, and the name under
`Workspaces` for a shared one. The relay is the only place those words are
spelled: MCP names workspaces by `path`, the Obsidian plugin puts each
workspace in a folder at its `path`, and Corliss shows it. A client builds
none of it.

In a token, groups are the `workspaces` claim (Corliss's word), an array of
group IDs such as `["7", "12"]`. A token without it is in no group. An ID is 1
to 64 ASCII letters, digits, `-` and `_`, and is opaque on purpose: a sync
client sends its token in a websocket URL, so the token names no group in
words. A shared workspace carries its group's name, which Corliss sends with
every `PUT /internal/workspaces`, a rename included.

**Admission.** A document joins a workspace only if the workspace admits its
creator: for a Private workspace, the member made it; for a shared one, its
creator's token named the group when they first sent it. So a member cannot
pull someone else's document into a workspace by writing its URL into a
folder, and a note stays in a shared workspace after its author leaves the
group.

Workspaces are made by the relay and nowhere else: a member's Private
workspace the first time any listing asks for it, a group's the first time
Corliss asks for it. The relay sees group IDs only, never names, which is why
a shared workspace waits for Corliss. No sync client makes one.

A member has one Private workspace. If a member has two, startup fails rather
than merge them silently.

**The admin listing.** `GET /internal/workspaces/all` answers:

```json
{
  "workspaces": [{ "owner_did": "<DID>", "...": "a workspace, as above" }],
  "unfiled": [{ "did": "<DID>", "docs": 3, "bytes": 1234 }]
}
```

- **It takes no parameters, on purpose.** The other listings name a member,
  and a request choosing whose workspaces it gets is the thing Corliss guards
  against. This one has nothing to choose: it is everyone's or a `401`. A
  query string is ignored rather than read. Who may see the answer is
  Corliss's question, asked by the admin gate on the one page that calls it.
- **Counts and sizes, never titles or text.** It walks no folder for names
  and reads no note. Seeing what members have stored is a different
  decision from seeing what they wrote.
- **`owner_did` is here and in no member's listing.** For a shared workspace
  it is the member who made it, which the group's other members have no need
  to learn.
- **`unfiled` is each creator's documents that no workspace reaches**, by
  `doc_creators`: deleted entries, a move cut off part way, a note whose
  folder never arrived, and entries of a type the relay does not index. With
  the workspaces' `bytes`, it adds up to what each member holds in storage.
  It is `null` until every workspace has been walked since startup, because
  until then an unwalked workspace's notes would be counted as unfiled.
- **It runs the size query over every workspace and every unfiled
  document.** That is fine at today's size, and it is what to revisit if the
  admin page gets slow.

**Filing a member's unfiled documents.** `scn-notes file-unfiled <did>
[--folder <name>] [--apply | --delete]` lists the documents of `<did>` that no
workspace reaches. With `--apply`, it links them into a new folder
(`Recovered` unless named) at the root of that member's Private workspace,
where they appear on every device. With `--delete`, it removes them instead,
each with everything it holds: their stored history and their creator rows,
in one transaction, after checking again that each is still the member's and
in no workspace.

- **Run it with the service stopped**, with the service's environment, so
  that nothing else writes the workspace's root folder at the same time. It
  waits for the index to walk every workspace, and exits once the folder is
  written.
- **It reads what the admin listing does not**: each note's name and first
  line, and each folder's title. Run it for a member who asked, and show the
  list to them.
- **Only the top of each tree is filed.** A deleted folder comes back whole
  with its notes inside it, and its notes are not filed a second time. Two
  entries with one name get the plugin's conflict name. Documents that are
  neither notes nor folders are listed and left where they are.
- **It refuses rather than guesses** when the workspace already has an entry
  with the folder's name.

### Attachments

Files and images in a workspace, stored in Postgres and addressed by their
SHA-256 within the workspace. The design is
[`docs/specs/0002-spec-attachment-storage`](docs/specs/0002-spec-attachment-storage/0002-spec-attachment-storage.md).
A folder document names one with an entry whose `url` is
`attachment:<sha256>`, written by the plugin after the upload; the bytes never
travel over sync.

An upload is `POST /v1/workspaces/{root_doc_id}/attachments` with the bytes
as the body, `Content-Type`, and `X-Content-SHA256` as 64 lowercase hex
characters. The answer is the metadata:

```json
{
  "sha256": "<64 hex>",
  "size": 184320,
  "content_type": "image/png",
  "workspace_root_doc_id": "<root document ID>",
  "url": "attachment:<64 hex>",
  "existing": false
}
```

- **`201`** stored it; **`200`** with `"existing": true` means the workspace
  already holds those bytes, and the body was not read. `HEAD` first to skip
  sending a file that is there.
- **Verified before it is stored.** The body is staged to a temporary file
  while it is hashed, and only a body matching `X-Content-SHA256` is written,
  row and chunks in one transaction. A mismatch is `422 hash_mismatch`, and a
  failed or interrupted upload leaves nothing behind.
- **Errors** are `{"error": "<code>"}`: `400` with `invalid_workspace`,
  `invalid_sha256` or `missing_content_type`; `413` with `too_large` or
  `quota_exceeded`; `422` with `hash_mismatch`. A workspace that does not
  exist and one the caller may not open are the same bare `404`, as is a hash
  the workspace does not hold.
- **A download** is the whole file, with `Content-Type` as uploaded,
  `Content-Length`, `Cache-Control: private, max-age=31536000, immutable`,
  `X-Content-Type-Options: nosniff`, and
  `Content-Security-Policy: default-src 'none'; sandbox`, so an uploaded SVG or
  HTML file runs no script in a browser. There is no `Range` or conditional
  request: clients compare hashes and keep whole files.
- **Access is the workspace's row**, the same rule as the listing, not the
  index, which is empty just after a restart.

### MCP tools

Every tool acts as the member the token names, in the groups it names. A
path starts with its workspace, the same path the Obsidian plugin puts the
file at: `Private/...` for the caller's own, `Workspaces/<name>/...` for a
shared one, in any letter case. Every path a tool returns is written the same
way. A path that starts with neither is refused with a pointer to
`list_notes`, and two shared workspaces with one name are refused rather than
guessed between.

| Tool | Does |
| --- | --- |
| `list_notes` | With no path, the caller's workspaces (`Private` and each `Workspaces/<name>`). With `Workspaces`, the shared ones. With a workspace or folder, what is in it. |
| `read_note` | A note's markdown |
| `search_notes` | Notes containing every word of a query, across every workspace, or in the workspace or folder given as `path`. The trash is left out unless `path` is inside it. |
| `create_note` | A new note at a path, with any folders on the way |
| `edit_note` | Replace one piece of a note's text with another |
| `append_note` | Add text to the end of a note |
| `note_history` | A note's changes, its text at an earlier version, or the diff between two versions |
| `move_note` | Move or rename a note or folder within its workspace, with any folders on the way |
| `trash_note` | Move a note or folder to `_TRASH/<its path>` in its workspace |
| `delete_note` | Remove a note or folder from its workspace for good |

The service is stateless: no session is issued and each request carries its
own token, so a relay restart needs nothing from the client.

#### Names

A new name, from `create_note` or `move_note`, is one path segment: not
empty, not `.` or `..`, no leading dot, and none of `* " \ / < > : | ?` or a
control character. Obsidian cannot write those as a file name on at least
one system it runs on, so a note with one could never reach a member's
devices. The refusal suggests the name with each such character made `-`.
A name that collides with another in the folder after NFC and case folding
is refused too.

#### Trash and delete

Two verbs, the same in every workspace, and any member of a shared workspace
may use both:

- **Trash** moves a note or folder to `_TRASH/<its path>` at the top of its
  workspace. `_TRASH` is an ordinary folder: it syncs, Obsidian shows it, and
  `move_note` out of it restores what is there. A name already taken there
  gets ` (2)`, ` (3)`, and a name no device can write is made fileable on the
  way in.
- **Delete** removes the entry for good, as deleting the file in Obsidian
  does. Deleting `_TRASH` or something in it empties the trash. The document
  itself is kept, open to its creator alone, and only `file-unfiled` lists it.

A move, trash or delete edits folder documents only; the note's document,
its text and its history are untouched. A move across folders adds the new
entry before removing the old one, so one cut off part way leaves the note
at two paths, which clients resolve, rather than at none. A note cannot move
to another workspace: a workspace admits only documents made for it.

#### History

`note_history` takes the same path and makes the same checks as `read_note`,
and never changes the note.

- **With no version**, it lists the note's changes newest first, in groups: a
  run of changes under one Automerge actor, which is one member's session on
  one device, or a stretch of their MCP edits. Each group has an `id`, the
  member's DID, the device's time at its first and last change, and the
  characters added and removed. It also has the member's `handle` when one
  is verified (see [Handles](#handles)), `"you": true` on the caller's own
  changes, and `"via": "mcp"` on changes made through these tools. `limit` caps the groups (20 by default, at
  most 100).
- **With `version`**, one group's `id`, it returns the note's text as that
  change left it. To restore it, create a new note from that text; nothing
  rewinds a note in place, since that would discard other members' later
  work.
- **With `version` and `compare_to`**, it returns what changed between them:
  each stretch of removed and added text, with the line it starts on.

A version is the note as one change left it: that change and everything it
was made on top of, not edits another device made at the same time.

Who made a change comes from the actor map (see [Status](#status-phase-b));
a change the relay cannot attribute shows as `unknown`, which is most edits
to shared-workspace notes from before v0.6.0.
Times are whatever each device's clock said, so they can be wrong or out of
order. The relay's own MCP edits carry its time from this version on; earlier
ones have none.

Removed text is shown, not hidden. Every member's device already syncs a
note's full history, so hiding it would protect nothing, and showing an
earlier version shows it anyway. Text deleted from a shared note stays
readable to everyone in that workspace.

## Storage

Tables created at startup. The deployment provisions the database and its
owning role, not the schema.

```sql
CREATE TABLE storage (key TEXT PRIMARY KEY, value BYTEA NOT NULL);
CREATE INDEX storage_key_prefix ON storage (key text_pattern_ops);

CREATE TABLE workspaces (
  root_doc_id    TEXT PRIMARY KEY,
  owner_did      TEXT NOT NULL,
  name           TEXT,
  created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
  last_change_at TIMESTAMPTZ,
  group_id       TEXT
);
CREATE UNIQUE INDEX workspaces_private ON workspaces (owner_did)
  WHERE group_id IS NULL;
CREATE UNIQUE INDEX workspaces_group ON workspaces (group_id)
  WHERE group_id IS NOT NULL;

CREATE TABLE doc_creators (
  doc_id      TEXT PRIMARY KEY,
  creator_did TEXT NOT NULL,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  groups      TEXT[] NOT NULL DEFAULT '{}'
);

CREATE TABLE actor_members (
  actor_id      TEXT PRIMARY KEY,
  did           TEXT NOT NULL,
  source        TEXT NOT NULL,
  first_seen_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE relay_jobs (name TEXT PRIMARY KEY, done_at TIMESTAMPTZ NOT NULL DEFAULT now());

CREATE TABLE attachments (
  workspace_root_doc_id TEXT NOT NULL REFERENCES workspaces ON DELETE CASCADE,
  sha256                BYTEA NOT NULL,
  content_type          TEXT NOT NULL,
  size                  BIGINT NOT NULL,
  chunk_size            INT NOT NULL DEFAULT 1048576,
  text_content          TEXT,
  description           TEXT,
  extractor             TEXT,
  extracted_at          TIMESTAMPTZ,
  created_by            TEXT NOT NULL,
  created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
  unreferenced_since    TIMESTAMPTZ,
  PRIMARY KEY (workspace_root_doc_id, sha256)
);
CREATE TABLE attachment_chunks (
  workspace_root_doc_id TEXT NOT NULL,
  sha256                BYTEA NOT NULL,
  chunk_no              INT NOT NULL,
  data                  BYTEA NOT NULL,  -- STORAGE EXTERNAL
  PRIMARY KEY (workspace_root_doc_id, sha256, chunk_no),
  FOREIGN KEY (workspace_root_doc_id, sha256) REFERENCES attachments ON DELETE CASCADE
);
```

`storage` holds the documents. `workspaces` names each workspace's creator,
its group if it has one, and its root document. `doc_creators` records who
first sent each document and the groups their token named then, and is what
decides ownership: losing it loses every member's access to their own notes,
so it is as much the store of record as `storage` is. `actor_members` maps
each Automerge actor to its member. `attachments` and `attachment_chunks`
hold attachment bytes in 1 MiB chunks, uncompressed because images and PDFs
already are. They are created whether or not attachments are enabled, and a
backup of the database carries them like every other table.

**From a relay before v0.7.0.** A database with a `vaults` table is first
brought up to v0.6.0's shape by the statements older relays ran, then
renamed in one transaction: `vaults` becomes `workspaces`, `workspace_id`
becomes `group_id`, `doc_creators.workspaces` becomes `groups`, and the
indexes follow. The data is untouched.

samod's `StorageKey` guarantees no component contains a `/`, so a key round
trips as `Display` out and `split('/')` back, with no escaping.

`text_pattern_ops` is load-bearing: the default opclass follows the database
collation and will not serve a `LIKE 'prefix%'` scan, which would quietly turn
every range read into a full scan of a table that only grows.

### Inspecting storage

A workspace's `bytes` is the one per-workspace figure: only the relay's
index knows which documents a workspace holds, so SQL alone cannot split
`storage` by workspace. `GET /internal/workspaces/all` gives it for every
workspace, with each member's
unfiled documents beside it. These answer the rest, in `psql` against the
relay's database.

```sql
-- The database and the storage table, on disk.
SELECT pg_size_pretty(pg_database_size(current_database())),
       pg_size_pretty(pg_total_relation_size('storage'));

-- Snapshot and incremental rows: many incrementals means not yet compacted.
SELECT split_part(key, '/', 2) AS kind, count(*),
       pg_size_pretty(sum(octet_length(value)))
FROM storage GROUP BY 1;

-- Documents nobody is recorded as sending: open to nobody, in no workspace.
-- This is how leftovers get spotted.
SELECT split_part(key, '/', 1) AS doc, sum(octet_length(value)) AS bytes
FROM storage
WHERE split_part(key, '/', 1) NOT IN (SELECT doc_id FROM doc_creators)
GROUP BY 1 ORDER BY 2 DESC;
```

## Naming

The software was called `scn-sync-relay` before v0.7.0. The software's own
names follow the crate: the binary, the systemd unit, the unix user, the
install paths and the `SCN_NOTES_` env prefix are all `scn-notes`. The
cluster's names for the service keep the old spelling on purpose: the zai-ops
role `sync_relay`, the `sync-relay` container and its CTID, and the
`scn_sync_relay` database. Renaming those would touch a recorded container
assignment and the database that holds the notes, for nothing a member sees.

## Building

```sh
cargo build --release
```

`Cargo.lock` and `rust-toolchain.toml` are committed, so two builds months
apart produce the same binary from the same contents. Build against the
target's glibc — building on macOS would need a cross-compile or a static musl
target.

## Testing

```sh
DATABASE_URL=postgres://localhost/postgres cargo test
```

Most tests need a Postgres server. `DATABASE_URL` names any database on it
that the user may create databases from: each test gets a database of its own
and drops it when it passes.

## Releasing

Before the version bump, check the lockfile against the RustSec advisory
database, and run `cargo update` if it finds something a compatible version
fixes (install once with `cargo install cargo-audit --locked`):

```sh
cargo audit
```

It must exit cleanly. An advisory that does not apply goes in
`.cargo/audit.toml` with the reason beside it. "Unmaintained" warnings do not
fail the run.

Deployment checks out a release tag, so the tag has to reach the remote. Merge
the version bump to `main`, then create the release on GitHub, which tags
`main` there:

```sh
gh release create v0.1.0 --generate-notes
git ls-remote --tags origin       # the check that matters
```

A tag that exists only locally fails at checkout with `pathspec 'v0.1.0' did
not match`, which reads like a bad version pin rather than an unpushed tag.

## License

Apache-2.0.
