//! What the tools do to a workspace's documents.
//!
//! A tool addresses a note by one path that starts with its workspace:
//! `Private/...` for the caller's own, `Workspaces/<name>/...` for a shared
//! one, the same paths the Obsidian plugin puts files at. The rest of the
//! path is resolved by walking folder documents from the workspace's root at
//! the time of the call, so a note with no folder entry cannot be reached by
//! any tool, and a note that has moved is found where it now is.
//!
//! Every document touched is checked twice over: through [`Authz::may_open`],
//! and against the workspace's admission rule ([`crate::authz::Holder::admits`]).
//! The second is what stops a link someone wrote into a folder from leading to
//! a document the workspace does not hold.
//!
//! Writes are splices into a note's text. Nothing here replaces a note whole:
//! a replace would discard whatever another device typed in the meantime.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use automerge::{
    transaction::Transactable, ActorId, Automerge, AutomergeError, ObjId, ObjType, ReadDoc,
    TextEncoding, Value, ROOT,
};
use samod::{AutomergeUrl, DocHandle, DocumentId};
use unicode_normalization::UnicodeNormalization;

use super::history::{self, History};
use crate::actors::as_actor;
use crate::auth::Caller;
use crate::authz::{Authz, Workspace, PRIVATE, WORKSPACES};
use crate::reach::{self, Entry, FOLDER, NOTE};

/// Why a tool could not do what it was asked.
#[derive(Debug)]
pub enum NoteError {
    /// The caller's to fix. The text is shown to them.
    Refused(String),
    /// Ours. Logged, and not described to the caller.
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for NoteError {
    fn from(e: E) -> Self {
        NoteError::Internal(e.into())
    }
}

pub(super) fn refuse<T>(why: impl Into<String>) -> Result<T> {
    Err(NoteError::Refused(why.into()))
}

pub(super) type Result<T> = std::result::Result<T, NoteError>;

/// The most entries a recursive listing or a search will walk.
const MAX_WALK: usize = 20_000;

/// A note or folder as a path leads to it.
#[derive(Clone, Debug)]
pub struct Item {
    pub name: String,
    pub is_folder: bool,
    pub id: DocumentId,
}

/// A note or folder with the path it was found at.
#[derive(Clone, Debug)]
pub struct Found {
    pub path: String,
    pub is_folder: bool,
    pub id: DocumentId,
}

/// A workspace a path names, and the rest of the path inside it.
#[derive(Clone, Debug)]
pub struct Located {
    pub root: DocumentId,
    /// The workspace's own path: `Private` or `Workspaces/<name>`.
    pub workspace: String,
    /// The path inside the workspace, empty for its top level.
    pub rest: String,
}

impl Located {
    /// A path inside this workspace, written out in full.
    pub fn full(&self, inside: &str) -> String {
        in_workspace(&self.workspace, inside)
    }
}

/// `inside` written out in full, starting with its workspace.
pub fn in_workspace(workspace: &str, inside: &str) -> String {
    if inside.is_empty() {
        workspace.to_string()
    } else {
        format!("{workspace}/{inside}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Workspace,
    Folder,
    Note,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Workspace => "workspace",
            Kind::Folder => "folder",
            Kind::Note => "note",
        }
    }
}

/// A listing entry, with its path written out in full.
#[derive(Clone, Debug)]
pub struct Listed {
    pub path: String,
    pub kind: Kind,
}

impl Listed {
    fn found(workspace: &str, found: Found) -> Self {
        Listed {
            path: in_workspace(workspace, &found.path),
            kind: if found.is_folder {
                Kind::Folder
            } else {
                Kind::Note
            },
        }
    }
}

/// One caller's view of the workspaces: everything here acts as `caller`.
pub struct Notes<'a> {
    pub authz: &'a Authz,
    pub caller: &'a Caller,
}

/// How two names are compared: equal after NFC and case folding. macOS and
/// iOS file systems cannot hold two names that differ only that way.
fn key(name: &str) -> String {
    name.nfc().collect::<String>().to_lowercase()
}

/// Split a path into its segments. A leading or trailing slash is tolerated;
/// `.` and `..` are not.
fn segments(path: &str) -> Result<Vec<&str>> {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.iter().any(|part| *part == "." || *part == "..") {
        return refuse("a path cannot contain . or ..");
    }
    Ok(parts)
}

/// The folder at the top of each workspace that `trash_note` moves things to.
/// An ordinary folder: it syncs, and moving something out of it restores it.
pub const TRASH: &str = "_TRASH";

/// Characters a file name cannot hold on at least one system Obsidian runs
/// on: Windows refuses them all, and Obsidian refuses `:` on macOS, iOS and
/// Android too. One set everywhere, so a name that syncs to one device syncs
/// to every device.
const UNFILEABLE: &[char] = &['*', '"', '\\', '/', '<', '>', ':', '|', '?'];

fn unfileable(c: char) -> bool {
    UNFILEABLE.contains(&c) || c.is_control()
}

/// A name with every character a file name cannot hold replaced by `-`.
fn fileable(name: &str) -> String {
    name.chars()
        .map(|c| if unfileable(c) { '-' } else { c })
        .collect()
}

/// Check a name that is about to be written, and return it in NFC.
///
/// A name a device cannot write as a file is refused here rather than
/// written: the plugin can only report it, never sync it, and the member
/// cannot reach it from Obsidian to fix it.
fn new_name(name: &str) -> Result<String> {
    if name.starts_with('.') {
        return refuse(format!("{name:?} starts with a dot, which is not synced"));
    }
    if let Some(c) = name.chars().find(|c| unfileable(*c)) {
        let what = if c.is_control() {
            "a control character".to_string()
        } else {
            format!("\"{c}\"")
        };
        return refuse(format!(
            "{name:?} has {what}, which Obsidian cannot use in a file name; try {:?}",
            fileable(name)
        ));
    }
    Ok(name.nfc().collect())
}

/// `name` within `folder`, either of which may be empty.
fn join(folder: &str, name: &str) -> String {
    match (folder.is_empty(), name.is_empty()) {
        (true, _) => name.to_string(),
        (_, true) => folder.to_string(),
        _ => format!("{folder}/{name}"),
    }
}

/// `path` itself, or anything under it, compared as names are.
fn within(path: &str, folder: &str) -> bool {
    let (path, folder) = (key(path), key(folder));
    path == folder || path.starts_with(&format!("{folder}/"))
}

/// The `n`th name to try for something whose own name is taken: ` (2)`
/// before a note's extension, after a folder's name.
fn numbered(name: &str, is_folder: bool, n: usize) -> String {
    match name.rfind('.') {
        Some(dot) if !is_folder && dot > 0 => format!("{} ({n}){}", &name[..dot], &name[dot..]),
        _ => format!("{name} ({n})"),
    }
}

/// The length of a string in the units this document counts text positions in.
fn width(encoding: TextEncoding, s: &str) -> usize {
    match encoding {
        TextEncoding::Utf8CodeUnit => s.len(),
        TextEncoding::Utf16CodeUnit => s.encode_utf16().count(),
        _ => s.chars().count(),
    }
}

/// Trim what `old` and `new` share at both ends, leaving the smallest change.
/// Returns the shared prefix and the differing middle of each.
fn narrow<'a>(old: &'a str, new: &'a str) -> (&'a str, &'a str, &'a str) {
    let prefix: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    let (old_rest, new_rest) = (&old[prefix..], &new[prefix..]);
    let suffix: usize = old_rest
        .chars()
        .rev()
        .zip(new_rest.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    (
        &old[..prefix],
        &old_rest[..old_rest.len() - suffix],
        &new_rest[..new_rest.len() - suffix],
    )
}

/// A note document: `{"@patchwork": {"type": "file"}, name, extension,
/// mimeType, content}`, with `content` a text object holding the text exactly.
#[cfg(test)]
pub(crate) fn new_note(
    name: &str,
    content: &str,
) -> std::result::Result<Automerge, AutomergeError> {
    note_in(Automerge::new(), name, content)
}

/// [`new_note`], written as `actor`.
fn new_note_by(
    actor: ActorId,
    name: &str,
    content: &str,
) -> std::result::Result<Automerge, AutomergeError> {
    note_in(Automerge::new().with_actor(actor), name, content)
}

fn note_in(
    mut doc: Automerge,
    name: &str,
    content: &str,
) -> std::result::Result<Automerge, AutomergeError> {
    let mut tx = doc.transaction();
    let patchwork = tx.put_object(ROOT, "@patchwork", ObjType::Map)?;
    reach::put_string(&mut tx, &patchwork, "type", "file")?;
    reach::put_string(&mut tx, &ROOT, "name", name)?;
    reach::put_string(&mut tx, &ROOT, "extension", NOTE)?;
    reach::put_string(&mut tx, &ROOT, "mimeType", "text/markdown")?;
    reach::put_string(&mut tx, &ROOT, "content", content)?;
    tx.commit_with(reach::stamped());
    Ok(doc)
}

/// A note's text object, or a refusal if the note is not shaped like one.
fn content_of(doc: &Automerge) -> Result<ObjId> {
    match doc.get(ROOT, "content")? {
        Some((Value::Object(ObjType::Text), content)) => Ok(content),
        _ => refuse("this note's content is not editable text"),
    }
}

impl Notes<'_> {
    /// May the caller reach this document through this folder?
    ///
    /// A folder the index has not walked yet, one a tool made a moment ago,
    /// is in no workspace so far. Then only what the caller made is reachable
    /// through it, which is the rule that held before groups.
    fn admitted(&self, folder: &DocumentId, doc: &DocumentId) -> bool {
        if !self.authz.may_open(self.caller, doc) {
            return false;
        }
        let Some(creator) = self.authz.creator(doc) else {
            return false;
        };
        match self.authz.holder_of(folder) {
            Some(holder) => holder.admits(&creator),
            None => creator.did == self.caller.did,
        }
    }

    async fn open(&self, doc: &DocumentId) -> Result<DocHandle> {
        match self.authz.open(doc).await {
            Some(handle) => Ok(handle),
            None => Err(NoteError::Internal(anyhow::anyhow!(
                "document {doc} is linked from a workspace and would not load"
            ))),
        }
    }

    /// The caller's workspaces: their Private workspace first, which every
    /// member has, then the shared ones by path.
    pub async fn workspaces(&self) -> Result<Vec<Workspace>> {
        let mut workspaces = self.authz.list_workspaces(self.caller).await?;
        workspaces.sort_by_key(|w| (w.group_id.is_some(), key(&w.path)));
        Ok(workspaces)
    }

    /// Where a full path leads: the workspace its first part names, and the
    /// rest of the path inside it.
    ///
    /// `Private/...` is the caller's Private workspace. `Workspaces/<name>/...`
    /// is the shared workspace of that name, in any letter case. Two shared
    /// workspaces with one name are refused rather than guessed between, since
    /// a write to the wrong one would land where other members can read it.
    pub async fn locate(&self, path: &str) -> Result<Located> {
        let parts = segments(path)?;
        let workspaces = self.workspaces().await?;
        let (chosen, used) = match parts.first() {
            Some(first) if key(first) == key(PRIVATE) => {
                (workspaces.iter().find(|w| w.group_id.is_none()), 1)
            }
            Some(first) if key(first) == key(WORKSPACES) => {
                let Some(name) = parts.get(1) else {
                    return refuse(format!(
                        "{WORKSPACES} holds your shared workspaces; name one, as in \
                         {WORKSPACES}/<name>/plan.md. list_notes with path {WORKSPACES:?} \
                         shows them"
                    ));
                };
                let mut named = workspaces.iter().filter(|w| {
                    w.group_id.is_some() && w.name.as_deref().is_some_and(|n| key(n) == key(name))
                });
                let first = named.next();
                if named.next().is_some() {
                    return refuse(format!(
                        "two shared workspaces are named {:?}; one of them needs renaming \
                         in Corliss",
                        format!("{WORKSPACES}/{name}")
                    ));
                }
                if first.is_none() {
                    return refuse(format!(
                        "you have no shared workspace named {name:?}; list_notes with path \
                         {WORKSPACES:?} shows the ones you have"
                    ));
                }
                (first, 2)
            }
            _ => {
                return refuse(format!(
                    "{path:?} is in no workspace: a path starts with {PRIVATE}/ or \
                     {WORKSPACES}/<name>/. list_notes with no path shows your workspaces"
                ))
            }
        };
        let workspace =
            chosen.ok_or_else(|| anyhow::anyhow!("the caller has no Private workspace"))?;
        Ok(Located {
            root: DocumentId::from_str(&workspace.root_doc_id)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?,
            workspace: workspace.path.clone(),
            rest: parts[used..].join("/"),
        })
    }

    /// Where a search looks: everything the caller can open with no path,
    /// every shared workspace at `Workspaces`, or one workspace or folder.
    pub async fn scopes(&self, path: &str) -> Result<Vec<Located>> {
        let parts = segments(path)?;
        let top = parts.is_empty();
        if top || (parts.len() == 1 && key(parts[0]) == key(WORKSPACES)) {
            let mut scopes = Vec::new();
            for workspace in self.workspaces().await? {
                if top || workspace.group_id.is_some() {
                    scopes.push(Located {
                        root: DocumentId::from_str(&workspace.root_doc_id)
                            .map_err(|e| anyhow::anyhow!("{e:?}"))?,
                        workspace: workspace.path.clone(),
                        rest: String::new(),
                    });
                }
            }
            return Ok(scopes);
        }
        Ok(vec![self.locate(path).await?])
    }

    /// What a path lists: the caller's workspaces at the top, the shared ones
    /// at `Workspaces`, and a workspace's folders below that. Every path
    /// returned starts with its workspace.
    pub async fn list_anywhere(&self, path: &str, recursive: bool) -> Result<Vec<Listed>> {
        let parts = segments(path)?;
        let top = parts.is_empty();
        if top || (parts.len() == 1 && key(parts[0]) == key(WORKSPACES)) {
            let mut listed = Vec::new();
            for workspace in self.workspaces().await? {
                if !top && workspace.group_id.is_none() {
                    continue;
                }
                listed.push(Listed {
                    path: workspace.path.clone(),
                    kind: Kind::Workspace,
                });
                if recursive {
                    let root = DocumentId::from_str(&workspace.root_doc_id)
                        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
                    for found in self.list(&root, "", true).await? {
                        listed.push(Listed::found(&workspace.path, found));
                    }
                }
            }
            return Ok(listed);
        }
        let located = self.locate(path).await?;
        Ok(self
            .list(&located.root, &located.rest, recursive)
            .await?
            .into_iter()
            .map(|found| Listed::found(&located.workspace, found))
            .collect())
    }

    /// Every entry of a folder as written, whatever its type or owner.
    async fn raw_entries(&self, folder: &DocumentId) -> Result<Vec<Entry>> {
        let handle = self.open(folder).await?;
        Ok(handle
            .with_document_async(|doc| reach::read_entries(doc))
            .await
            .map_err(|_| anyhow::anyhow!("repo stopped"))?)
    }

    /// The notes and folders in a folder, by name.
    ///
    /// Where two entries' names collide, the one whose URL sorts lowest is the
    /// one the name refers to. Clients rename the others.
    async fn items(&self, folder: &DocumentId) -> Result<Vec<Item>> {
        let mut by_key: HashMap<String, (String, Item)> = HashMap::new();
        for entry in self.raw_entries(folder).await? {
            if entry.kind != FOLDER && entry.kind != NOTE {
                continue;
            }
            let Some(id) = entry.doc_id() else { continue };
            if !self.admitted(folder, &id) {
                continue;
            }
            let item = Item {
                is_folder: entry.kind == FOLDER,
                name: entry.name,
                id,
            };
            match by_key.entry(key(&item.name)) {
                std::collections::hash_map::Entry::Occupied(mut held) => {
                    if entry.url < held.get().0 {
                        held.insert((entry.url, item));
                    }
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert((entry.url, item));
                }
            }
        }
        let mut items: Vec<Item> = by_key.into_values().map(|(_, item)| item).collect();
        items.sort_by_key(|item| key(&item.name));
        Ok(items)
    }

    async fn child(&self, folder: &DocumentId, name: &str) -> Result<Option<Item>> {
        let wanted = key(name);
        Ok(self
            .items(folder)
            .await?
            .into_iter()
            .find(|item| key(&item.name) == wanted))
    }

    /// Follow a path from a workspace's root. An empty path is the root itself.
    ///
    /// Returns what the path leads to, and the path as the folders spell it,
    /// which may differ from the one asked for in letter case.
    async fn resolve(&self, root: &DocumentId, path: &str) -> Result<Option<(Item, String)>> {
        let mut at = Item {
            name: String::new(),
            is_folder: true,
            id: root.clone(),
        };
        let mut names = Vec::new();
        for segment in segments(path)? {
            if !at.is_folder {
                return Ok(None);
            }
            match self.child(&at.id, segment).await? {
                Some(item) => at = item,
                None => return Ok(None),
            }
            names.push(at.name.clone());
        }
        Ok(Some((at, names.join("/"))))
    }

    async fn note(&self, root: &DocumentId, path: &str) -> Result<DocHandle> {
        match self.resolve(root, path).await? {
            Some((item, _)) if !item.is_folder => self.open(&item.id).await,
            Some(_) => refuse(format!("{path} is a folder, not a note")),
            None => refuse(format!("no note at {path}")),
        }
    }

    /// The notes and folders under a path, one level or all the way down.
    pub async fn list(&self, root: &DocumentId, path: &str, recursive: bool) -> Result<Vec<Found>> {
        let (start, prefix) = match self.resolve(root, path).await? {
            Some((item, spelled)) if item.is_folder => (item, spelled),
            Some(_) => return refuse(format!("{path} is a note, not a folder")),
            None => return refuse(format!("no folder at {path}")),
        };

        let mut found = Vec::new();
        let mut seen = HashSet::from([start.id.clone()]);
        let mut queue = vec![(prefix, start.id)];
        while let Some((prefix, folder)) = queue.pop() {
            for item in self.items(&folder).await? {
                let path = if prefix.is_empty() {
                    item.name.clone()
                } else {
                    format!("{prefix}/{}", item.name)
                };
                // A folder linked from two places is walked once.
                if item.is_folder && recursive && seen.insert(item.id.clone()) {
                    queue.push((path.clone(), item.id.clone()));
                }
                found.push(Found {
                    path,
                    is_folder: item.is_folder,
                    id: item.id,
                });
                if found.len() >= MAX_WALK {
                    return refuse(format!(
                        "more than {MAX_WALK} entries; list a folder further down"
                    ));
                }
            }
        }
        found.sort_by_key(|found| key(&found.path));
        Ok(found)
    }

    pub async fn read(&self, root: &DocumentId, path: &str) -> Result<String> {
        self.read_doc(&self.note(root, path).await?).await
    }

    pub async fn read_doc(&self, handle: &DocHandle) -> Result<String> {
        let text = handle
            .with_document_async(|doc| reach::read_string(doc, &ROOT, "content"))
            .await
            .map_err(|_| anyhow::anyhow!("repo stopped"))?;
        match text {
            Some(text) => Ok(text),
            None => refuse("this note has no text content"),
        }
    }

    /// A note's history: its changes with no version, its text at one
    /// version, or what changed between two. Reached the way [`Notes::read`]
    /// reaches a note, with the same checks.
    pub async fn history(
        &self,
        root: &DocumentId,
        path: &str,
        version: Option<String>,
        compare_to: Option<String>,
        limit: usize,
    ) -> Result<History> {
        self.note(root, path)
            .await?
            .with_document_async(move |doc| {
                let doc = &*doc;
                match (version, compare_to) {
                    (None, None) => {
                        let (groups, more) = history::groups(doc, limit)?;
                        Ok(History::Changes { groups, more })
                    }
                    (Some(at), None) => Ok(History::Text(history::text_at(
                        doc,
                        history::version(doc, &at)?,
                    )?)),
                    (Some(a), Some(b)) => Ok(History::Diff(history::diff(
                        doc,
                        history::version(doc, &a)?,
                        history::version(doc, &b)?,
                    )?)),
                    (None, Some(_)) => refuse("compare_to needs a version to compare it with"),
                }
            })
            .await
            .map_err(|_| anyhow::anyhow!("repo stopped"))?
    }

    /// The actor the caller's edits are written under, so history shows them
    /// as the caller's rather than the relay's.
    async fn actor(&self) -> Result<ActorId> {
        Ok(self.authz.mcp_actor(&self.caller.did).await?)
    }

    /// Store a new document as the caller's and return its URL.
    async fn store(&self, doc: Automerge) -> Result<String> {
        let handle = self
            .authz
            .0
            .repo
            .create(doc)
            .await
            .map_err(|_| anyhow::anyhow!("repo stopped"))?;
        self.authz
            .record_creator(handle.document_id(), self.caller)
            .await?;
        Ok(AutomergeUrl::from(handle.document_id()).to_string())
    }

    async fn link(&self, folder: &DocumentId, name: String, kind: &str, url: String) -> Result<()> {
        let entry = Entry {
            name,
            kind: kind.to_string(),
            url,
        };
        let actor = self.actor().await?;
        self.open(folder)
            .await?
            .with_document_async(move |doc| {
                as_actor(doc, actor, |doc| reach::add_entry(doc, &entry))
            })
            .await
            .map_err(|_| anyhow::anyhow!("repo stopped"))??;
        Ok(())
    }

    /// Does any entry in the folder, of any type, collide with this name?
    async fn taken(&self, folder: &DocumentId, name: &str) -> Result<bool> {
        let wanted = key(name);
        Ok(self
            .raw_entries(folder)
            .await?
            .iter()
            .any(|entry| key(&entry.name) == wanted))
    }

    /// Create a note at a path, making any folders on the way that are missing.
    /// Refuses a path that already has an entry.
    pub async fn create(&self, root: &DocumentId, path: &str, content: &str) -> Result<String> {
        let mut parts = segments(path)?;
        let Some(file) = parts.pop() else {
            return refuse("give the note a path, such as Projects/plan.md");
        };
        if !file.ends_with(".md") || file == ".md" {
            return refuse("a note's name ends in .md");
        }
        let file = new_name(file)?;
        let (folder, at) = self.make_folders(root, &parts).await?;

        if self.taken(&folder, &file).await? {
            return refuse(format!(
                "{path} already exists; use edit_note or append_note"
            ));
        }
        // The note first, then its entry: an entry is never left pointing at
        // a document that does not exist.
        let url = self
            .store(new_note_by(self.actor().await?, &file, content)?)
            .await?;
        self.link(&folder, file.clone(), NOTE, url).await?;

        Ok(if at.is_empty() {
            file
        } else {
            format!("{at}/{file}")
        })
    }

    /// The folder these segments name under a workspace's root, made with
    /// any folders on the way that are missing. Returns it and its path.
    async fn make_folders(
        &self,
        root: &DocumentId,
        parts: &[&str],
    ) -> Result<(DocumentId, String)> {
        let mut folder = root.clone();
        let mut at = String::new();
        for part in parts {
            at = join(&at, part);
            folder = match self.child(&folder, part).await? {
                Some(item) if item.is_folder => item.id,
                Some(_) => return refuse(format!("{at} is a note, not a folder")),
                None if self.taken(&folder, part).await? => {
                    return refuse(format!("{at} exists and is not a folder this tool can use"));
                }
                None => {
                    let name = new_name(part)?;
                    let url = self
                        .store(reach::new_folder_by(self.actor().await?, &name)?)
                        .await?;
                    self.link(&folder, name, FOLDER, url.clone()).await?;
                    AutomergeUrl::from_str(&url)
                        .map_err(|e| anyhow::anyhow!("{e:?}"))?
                        .document_id()
                        .clone()
                }
            };
        }
        Ok((folder, at))
    }

    /// The note or folder at a path, with the folder holding it and that
    /// folder's path as the folders spell it.
    async fn entry_at(&self, root: &DocumentId, path: &str) -> Result<(DocumentId, String, Item)> {
        let mut parts = segments(path)?;
        let Some(last) = parts.pop() else {
            return refuse(
                "give the path of a note or folder inside the workspace, not the workspace itself",
            );
        };
        let nothing = || refuse(format!("nothing at {path}"));
        let (parent, spelled) = match self.resolve(root, &parts.join("/")).await? {
            Some((item, spelled)) if item.is_folder => (item.id, spelled),
            _ => return nothing(),
        };
        match self.child(&parent, last).await? {
            Some(item) => Ok((parent, spelled, item)),
            None => nothing(),
        }
    }

    /// Edit a folder document as the caller.
    async fn change_folder<R: Send + 'static>(
        &self,
        folder: &DocumentId,
        write: impl FnOnce(&mut Automerge) -> std::result::Result<R, AutomergeError> + Send + 'static,
    ) -> Result<R> {
        let actor = self.actor().await?;
        Ok(self
            .open(folder)
            .await?
            .with_document_async(move |doc| as_actor(doc, actor, write))
            .await
            .map_err(|_| anyhow::anyhow!("repo stopped"))??)
    }

    /// Move or rename a note or folder within its workspace, and return its
    /// new path. Folders on the way that are missing are made.
    ///
    /// The document is untouched: only folder entries change, so its text and
    /// history go with it. Across folders the new entry is added before the
    /// old one goes, the order the plugin uses, so a move cut off part way
    /// leaves the note at two paths rather than at none.
    pub async fn move_to(&self, root: &DocumentId, from: &str, to: &str) -> Result<String> {
        let (source, _, item) = self.entry_at(root, from).await?;
        let mut parts = segments(to)?;
        let Some(name) = parts.pop() else {
            return refuse("give the new path, inside the same workspace");
        };
        if !item.is_folder && (!name.ends_with(".md") || name == ".md") {
            return refuse("a note's name ends in .md");
        }
        let name = new_name(name)?;
        self.move_item(root, source, &item, &parts, name).await
    }

    /// [`Notes::move_to`] with the destination already checked.
    async fn move_item(
        &self,
        root: &DocumentId,
        source: DocumentId,
        item: &Item,
        parts: &[&str],
        name: String,
    ) -> Result<String> {
        // Everything is checked before anything is made, so a refused move
        // leaves no new folder behind.
        let mut at = String::new();
        let mut existing = Some(root.clone());
        for part in parts {
            at = join(&at, part);
            let Some(folder) = existing.clone() else {
                break;
            };
            existing = match self.child(&folder, part).await? {
                Some(found) if found.id == item.id => {
                    return refuse(format!("a folder cannot move inside itself, as {at} would"));
                }
                Some(found) if found.is_folder => Some(found.id),
                Some(_) => return refuse(format!("{at} is a note, not a folder")),
                None => None,
            };
        }
        let to = join(&at, &name);
        if let Some(folder) = &existing {
            let wanted = key(&name);
            let clash = self.raw_entries(folder).await?.into_iter().any(|entry| {
                key(&entry.name) == wanted && entry.doc_id().as_ref() != Some(&item.id)
            });
            if clash {
                return refuse(format!("{to} already exists"));
            }
        }

        let (destination, at) = self.make_folders(root, parts).await?;
        let id = item.id.clone();
        if destination == source {
            let new = name.clone();
            self.change_folder(&source, move |doc| reach::rename_entry(doc, &id, &new))
                .await?;
        } else {
            let kind = if item.is_folder { FOLDER } else { NOTE };
            let url = AutomergeUrl::from(&item.id).to_string();
            self.link(&destination, name.clone(), kind, url).await?;
            self.change_folder(&source, move |doc| reach::remove_entries(doc, &id))
                .await?;
        }
        Ok(join(&at, &name))
    }

    /// Move a note or folder to `_TRASH/<its path>` in its workspace, and
    /// return where it went. A name already taken there gets ` (2)`, ` (3)`.
    ///
    /// Names on the way are made fileable, so something stuck because its
    /// name has a character a device refuses does not stay stuck in the trash.
    pub async fn trash(&self, root: &DocumentId, path: &str) -> Result<String> {
        let (source, parent, item) = self.entry_at(root, path).await?;
        if within(&join(&parent, &item.name), TRASH) {
            return refuse(format!(
                "{path} is already in the trash; delete_note removes it for good"
            ));
        }
        let folders: Vec<String> = std::iter::once(TRASH.to_string())
            .chain(segments(&parent)?.into_iter().map(fileable))
            .collect();
        let parts: Vec<&str> = folders.iter().map(String::as_str).collect();
        let base = fileable(&item.name);
        let mut name = base.clone();
        for n in 2.. {
            if self
                .resolve(root, &join(&parts.join("/"), &name))
                .await?
                .is_none()
            {
                break;
            }
            name = numbered(&base, item.is_folder, n);
        }
        self.move_item(root, source, &item, &parts, name).await
    }

    /// Remove a note or folder from its workspace for good, and return its
    /// path and, for a folder, how many notes went with it.
    ///
    /// Its entry goes, and nothing reaches the document after. The document
    /// itself is kept, as one deleted in Obsidian is: open to its creator
    /// alone, and only `file-unfiled` lists it.
    pub async fn delete(&self, root: &DocumentId, path: &str) -> Result<(String, usize)> {
        let (parent, spelled, item) = self.entry_at(root, path).await?;
        let path = join(&spelled, &item.name);
        let inside = if item.is_folder {
            self.list(root, &path, true)
                .await?
                .iter()
                .filter(|found| !found.is_folder)
                .count()
        } else {
            0
        };
        let id = item.id.clone();
        self.change_folder(&parent, move |doc| reach::remove_entries(doc, &id))
            .await?;
        Ok((path, inside))
    }

    /// Replace `old` with `new` in a note, and return how many places changed.
    ///
    /// With one match, or `replace_all`, each is spliced where it stands.
    /// Several matches without `replace_all` is refused: guessing which one
    /// was meant is how a model edits the wrong paragraph.
    pub async fn edit(
        &self,
        root: &DocumentId,
        path: &str,
        old: String,
        new: String,
        replace_all: bool,
    ) -> Result<usize> {
        if old.is_empty() {
            return refuse("old_text is empty; use append_note to add text");
        }
        if old == new {
            return refuse("old_text and new_text are the same");
        }
        let actor = self.actor().await?;
        self.note(root, path)
            .await?
            .with_document_async(move |doc| {
                as_actor(doc, actor, |doc| {
                    let content = content_of(doc)?;
                    let text = doc.text(&content)?;
                    let matches: Vec<usize> = text.match_indices(&old).map(|(at, _)| at).collect();
                    match matches.len() {
                        0 => return refuse("old_text was not found in the note"),
                        1 => {}
                        n if !replace_all => {
                            return refuse(format!(
                                "old_text matches {n} places; include more of the surrounding \
                             text, or set replace_all"
                            ));
                        }
                        _ => {}
                    }

                    let encoding = doc.text_encoding();
                    let (prefix, old_middle, new_middle) = narrow(&old, &new);
                    let mut tx = doc.transaction();
                    // Last match first, so the positions of the earlier ones hold.
                    for at in matches.iter().rev() {
                        let position = width(encoding, &text[..*at]) + width(encoding, prefix);
                        let delete = width(encoding, old_middle) as isize;
                        tx.splice_text(&content, position, delete, new_middle)?;
                    }
                    tx.commit_with(reach::stamped());
                    Ok(matches.len())
                })
            })
            .await
            .map_err(|_| anyhow::anyhow!("repo stopped"))?
    }

    /// Add text to the end of a note, starting on a new line.
    pub async fn append(&self, root: &DocumentId, path: &str, text: String) -> Result<()> {
        if text.is_empty() {
            return refuse("text is empty");
        }
        let actor = self.actor().await?;
        self.note(root, path)
            .await?
            .with_document_async(move |doc| {
                as_actor(doc, actor, |doc| {
                    let content = content_of(doc)?;
                    let existing = doc.text(&content)?;
                    let separator = if existing.is_empty() || existing.ends_with('\n') {
                        ""
                    } else {
                        "\n"
                    };
                    let end = doc.length(&content);
                    let mut tx = doc.transaction();
                    tx.splice_text(&content, end, 0, &format!("{separator}{text}"))?;
                    tx.commit_with(reach::stamped());
                    Ok(())
                })
            })
            .await
            .map_err(|_| anyhow::anyhow!("repo stopped"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_leaves_only_what_differs() {
        assert_eq!(
            narrow("the quick fox", "the slow fox"),
            ("the ", "quick", "slow")
        );
        assert_eq!(narrow("abc", "abcd"), ("abc", "", "d"));
        assert_eq!(narrow("abcd", "abc"), ("abc", "d", ""));
        assert_eq!(narrow("aXa", "aa"), ("a", "X", ""));
        assert_eq!(narrow("old", "new"), ("", "old", "new"));
        // Shared characters are whole characters, never half of one.
        assert_eq!(narrow("é1", "é2"), ("é", "1", "2"));
        assert_eq!(narrow("1é", "2é"), ("", "1", "2"));
    }

    #[test]
    fn width_counts_in_the_documents_units() {
        assert_eq!(width(TextEncoding::UnicodeCodePoint, "a😀é"), 3);
        assert_eq!(width(TextEncoding::Utf16CodeUnit, "a😀é"), 4);
        assert_eq!(width(TextEncoding::Utf8CodeUnit, "a😀é"), 7);
    }

    #[test]
    fn names_compare_after_nfc_and_case_folding() {
        // "é" precomposed and as "e" plus a combining accent.
        assert_eq!(key("Caf\u{e9}.md"), key("cafe\u{301}.MD"));
        assert_ne!(key("a.md"), key("b.md"));
    }

    #[test]
    fn paths_split_into_segments() {
        assert_eq!(
            segments("/Projects//plan.md/").unwrap(),
            ["Projects", "plan.md"]
        );
        assert!(segments("").unwrap().is_empty());
        assert!(matches!(segments("a/../b"), Err(NoteError::Refused(_))));
    }
}
