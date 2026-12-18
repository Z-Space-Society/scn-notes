//! Which documents each workspace reaches.
//!
//! A workspace's root is a folder document, a folder lists entries, and an entry
//! points at a note or another folder. Walking from the root gives the set of
//! documents in the workspace. That set is what paths, tools and search work from.
//!
//! It is derived and rebuildable: never authoritative, never persisted. The
//! authority is the folder documents themselves plus `doc_creators`.
//!
//! **Admission rule.** A document joins a workspace's set only if the workspace's
//! holder admits its creator ([`Holder::admits`]): for a member's workspace, the
//! member created it; for a group's, someone in the group did. Without
//! that, a member could reach someone else's document by writing its URL into
//! their own folder.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use automerge::{
    transaction::Transactable, ActorId, Automerge, AutomergeError, ObjType, ReadDoc, ROOT,
};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use samod::{AutomergeUrl, DocHandle, DocumentId};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::authz::{Authz, Holder};

/// The shortest gap between two rebuilds of one workspace. A first import changes
/// folder documents thousands of times.
const REBUILD_INTERVAL: Duration = Duration::from_secs(1);

/// How long to wait for a document the index expects the relay to hold.
const LOAD_TIMEOUT: Duration = Duration::from_secs(10);

/// How many rebuilds in a row may go looking for a folder that will not load.
const MAX_LOAD_RETRIES: u8 = 5;

/// How often changed workspaces have `last_change_at` written. Never per edit.
const LAST_CHANGE_FLUSH: Duration = Duration::from_secs(60);

/// The entry type that marks a folder. Every other type is a file extension.
pub(crate) const FOLDER: &str = "folder";
/// The only file type the relay acts on.
pub(crate) const NOTE: &str = "md";

#[derive(Default)]
pub(crate) struct Index {
    workspaces: HashMap<DocumentId, WorkspaceReach>,
    /// Every reachable document, and the root of the workspace that reaches it.
    doc_to_root: HashMap<DocumentId, DocumentId>,
}

struct WorkspaceReach {
    holder: Holder,
    docs: HashSet<DocumentId>,
    /// Linked from a folder, creator not yet known. A folder change can arrive
    /// before the linked note's first frame.
    pending: HashSet<DocumentId>,
    /// Asks the workspace's task for a rebuild. Holds at most one request, which is
    /// what collapses a burst of folder changes into one walk.
    wake: Arc<Notify>,
    /// One task per reachable document, listening for changes.
    watchers: HashMap<DocumentId, JoinHandle<()>>,
    load_retries: u8,
    /// How many notes the last walk found. `None` until the first walk, when
    /// `docs` holds only the root and would understate the workspace.
    notes: Option<usize>,
    last_change: Option<DateTime<Utc>>,
    /// `last_change` is newer than the table.
    unsaved: bool,
}

impl Index {
    /// Who holds the workspace a document is in, if any.
    pub(crate) fn holder_of(&self, doc: &DocumentId) -> Option<&Holder> {
        let root = self.doc_to_root.get(doc)?;
        self.workspaces.get(root).map(|workspace| &workspace.holder)
    }

    /// The root of the workspace a document is in, if any.
    pub(crate) fn workspace_of(&self, doc: &DocumentId) -> Option<&DocumentId> {
        self.doc_to_root.get(doc)
    }

    /// Has every workspace been walked at least once? Until then a document can
    /// look as if no workspace reaches it only because its workspace's walk is still
    /// to come.
    pub(crate) fn all_walked(&self) -> bool {
        self.workspaces
            .values()
            .all(|workspace| workspace.notes.is_some())
    }

    /// Put a workspace back in its state before its first walk.
    #[cfg(test)]
    pub(crate) fn forget_walk(&mut self, root: &DocumentId) {
        if let Some(workspace) = self.workspaces.get_mut(root) {
            workspace.notes = None;
        }
    }

    pub(crate) fn last_change(&self, root: &DocumentId) -> Option<DateTime<Utc>> {
        self.workspaces.get(root)?.last_change
    }

    pub(crate) fn note_count(&self, root: &DocumentId) -> Option<usize> {
        self.workspaces.get(root)?.notes
    }

    /// Every document in a workspace, once it has been walked.
    pub(crate) fn docs_of(&self, root: &DocumentId) -> Option<Vec<DocumentId>> {
        let workspace = self.workspaces.get(root)?;
        workspace.notes?;
        Some(workspace.docs.iter().cloned().collect())
    }

    /// A creator has just been recorded: rebuild any workspace that was waiting to
    /// learn it.
    pub(crate) fn wake_pending(&self, doc: &DocumentId) {
        for workspace in self.workspaces.values() {
            if workspace.pending.contains(doc) {
                workspace.wake.notify_one();
            }
        }
    }
}

/// One line of a folder document's `docs` list.
#[derive(Debug, PartialEq)]
pub(crate) struct Entry {
    pub name: String,
    pub kind: String,
    pub url: String,
}

impl Entry {
    pub(crate) fn doc_id(&self) -> Option<DocumentId> {
        Some(
            AutomergeUrl::from_str(&self.url)
                .ok()?
                .document_id()
                .clone(),
        )
    }
}

/// Read a string that may be stored either way.
///
/// The JS client writes a string as a text object. Older writers and other
/// tools store a scalar. Both mean the same thing here.
pub(crate) fn read_string(doc: &Automerge, obj: &automerge::ObjId, key: &str) -> Option<String> {
    match doc.get(obj, key).ok()?? {
        (automerge::Value::Object(ObjType::Text), id) => doc.text(id).ok(),
        (automerge::Value::Scalar(scalar), _) => Some(scalar.as_str()?.to_string()),
        _ => None,
    }
}

pub(crate) fn put_string(
    tx: &mut impl Transactable,
    obj: &automerge::ObjId,
    key: &str,
    value: &str,
) -> Result<(), AutomergeError> {
    let text = tx.put_object(obj, key, ObjType::Text)?;
    tx.splice_text(&text, 0, 0, value)
}

/// The entries of a folder document. An entry missing a field is skipped, and
/// a document that is not a folder has none.
pub(crate) fn read_entries(doc: &Automerge) -> Vec<Entry> {
    let Ok(Some((automerge::Value::Object(ObjType::List), docs))) = doc.get(ROOT, "docs") else {
        return Vec::new();
    };
    (0..doc.length(&docs))
        .filter_map(|i| {
            let (automerge::Value::Object(ObjType::Map), entry) = doc.get(&docs, i).ok()?? else {
                return None;
            };
            Some(Entry {
                name: read_string(doc, &entry, "name")?,
                kind: read_string(doc, &entry, "type")?,
                url: read_string(doc, &entry, "url")?,
            })
        })
        .collect()
}

/// An empty folder document: `{"@patchwork": {"type": "folder"}, title, docs}`.
///
/// Strings are written as text objects, the way the JS client writes them, so
/// a client reads the same shape whichever side made the folder.
pub(crate) fn new_folder(title: &str) -> Result<Automerge, AutomergeError> {
    folder_in(Automerge::new(), title)
}

/// [`new_folder`], written as `actor`.
pub(crate) fn new_folder_by(actor: ActorId, title: &str) -> Result<Automerge, AutomergeError> {
    folder_in(Automerge::new().with_actor(actor), title)
}

/// Commit options that stamp the time, so a change the relay writes shows
/// when it was made in a note's history, as a device's change does.
pub(crate) fn stamped() -> automerge::transaction::CommitOptions {
    automerge::transaction::CommitOptions::default().with_time(Utc::now().timestamp())
}

fn folder_in(mut doc: Automerge, title: &str) -> Result<Automerge, AutomergeError> {
    let mut tx = doc.transaction();
    let patchwork = tx.put_object(ROOT, "@patchwork", ObjType::Map)?;
    put_string(&mut tx, &patchwork, "type", FOLDER)?;
    put_string(&mut tx, &ROOT, "title", title)?;
    tx.put_object(ROOT, "docs", ObjType::List)?;
    tx.commit_with(stamped());
    Ok(doc)
}

/// Append an entry to a folder document's `docs` list.
pub(crate) fn add_entry(doc: &mut Automerge, entry: &Entry) -> Result<(), AutomergeError> {
    let Some((automerge::Value::Object(ObjType::List), docs)) = doc.get(ROOT, "docs")? else {
        return Err(AutomergeError::InvalidOp(ObjType::Map));
    };
    let mut tx = doc.transaction();
    let item = tx.insert_object(&docs, tx.length(&docs), ObjType::Map)?;
    put_string(&mut tx, &item, "name", &entry.name)?;
    put_string(&mut tx, &item, "type", &entry.kind)?;
    put_string(&mut tx, &item, "url", &entry.url)?;
    tx.commit_with(stamped());
    Ok(())
}

/// The `docs` list of a folder document, and the index of every entry for
/// `doc`, last first.
fn entries_for(
    doc: &Automerge,
    target: &DocumentId,
) -> Result<(automerge::ObjId, Vec<usize>), AutomergeError> {
    let Some((automerge::Value::Object(ObjType::List), docs)) = doc.get(ROOT, "docs")? else {
        return Err(AutomergeError::InvalidOp(ObjType::Map));
    };
    let mut found = Vec::new();
    for i in (0..doc.length(&docs)).rev() {
        let Some((automerge::Value::Object(ObjType::Map), entry)) = doc.get(&docs, i)? else {
            continue;
        };
        let url = read_string(doc, &entry, "url");
        let id = url.and_then(|url| Some(AutomergeUrl::from_str(&url).ok()?.document_id().clone()));
        if id.as_ref() == Some(target) {
            found.push(i);
        }
    }
    Ok((docs, found))
}

/// Give the entry for `target` a new name, in one change, so no device sees
/// it at two paths. False when the folder has no entry for it.
pub(crate) fn rename_entry(
    doc: &mut Automerge,
    target: &DocumentId,
    name: &str,
) -> Result<bool, AutomergeError> {
    let (docs, found) = entries_for(doc, target)?;
    let Some(&i) = found.last() else {
        return Ok(false);
    };
    let mut tx = doc.transaction();
    let Some((automerge::Value::Object(ObjType::Map), entry)) = tx.get(&docs, i)? else {
        return Ok(false);
    };
    put_string(&mut tx, &entry, "name", name)?;
    tx.commit_with(stamped());
    Ok(true)
}

/// Remove every entry for `target`, in case a duplicate was left by a move
/// cut off part way. Returns how many went.
pub(crate) fn remove_entries(
    doc: &mut Automerge,
    target: &DocumentId,
) -> Result<usize, AutomergeError> {
    let (docs, found) = entries_for(doc, target)?;
    if found.is_empty() {
        return Ok(0);
    }
    let mut tx = doc.transaction();
    // Last first, so each index still names the entry it was found at.
    for &i in &found {
        tx.delete(&docs, i)?;
    }
    tx.commit_with(stamped());
    Ok(found.len())
}

impl Authz {
    /// Begin indexing a workspace: now, and again whenever one of its folders
    /// changes, at most once per [`REBUILD_INTERVAL`].
    pub(crate) fn start_workspace(
        &self,
        root: DocumentId,
        holder: Holder,
        last_change: Option<DateTime<Utc>>,
    ) {
        let wake = Arc::new(Notify::new());
        {
            let mut index = self.0.reach.write().unwrap();
            // The root is in its own workspace from the start, before any walk.
            index.doc_to_root.insert(root.clone(), root.clone());
            index.workspaces.insert(
                root.clone(),
                WorkspaceReach {
                    holder,
                    docs: HashSet::from([root.clone()]),
                    pending: HashSet::new(),
                    wake: Arc::clone(&wake),
                    watchers: HashMap::new(),
                    load_retries: 0,
                    notes: None,
                    last_change,
                    unsaved: false,
                },
            );
        }

        wake.notify_one();
        let authz = self.clone();
        tokio::spawn(async move {
            loop {
                wake.notified().await;
                authz.rebuild(&root).await;
                tokio::time::sleep(REBUILD_INTERVAL).await;
            }
        });
    }

    pub(crate) async fn open(&self, doc: &DocumentId) -> Option<DocHandle> {
        match tokio::time::timeout(LOAD_TIMEOUT, self.0.repo.find(doc.clone())).await {
            Ok(Ok(handle)) => handle,
            _ => None,
        }
    }

    /// Walk the workspace's folders from its root and replace its reachable set.
    async fn rebuild(&self, root: &DocumentId) {
        let Some((holder, wake)) = self
            .0
            .reach
            .read()
            .unwrap()
            .workspaces
            .get(root)
            .map(|workspace| (workspace.holder.clone(), Arc::clone(&workspace.wake)))
        else {
            return;
        };

        let mut docs = HashSet::from([root.clone()]);
        let mut pending = HashSet::new();
        let mut folders = vec![root.clone()];
        let mut notes = Vec::new();
        let mut loaded = HashMap::new();
        let mut missing_folder = false;

        while let Some(folder) = folders.pop() {
            let Some(handle) = self.open(&folder).await else {
                missing_folder = true;
                continue;
            };
            // Listen before reading, so a change that lands during the read
            // still asks for another walk.
            let changes = handle.changes();
            let entries = handle
                .with_document_async(|doc| read_entries(doc))
                .await
                .unwrap_or_default();
            loaded.insert(folder, (handle, changes));

            for entry in entries {
                // Anything that is not a folder or a note is left alone: not
                // walked, not listed, not admitted.
                if entry.kind != FOLDER && entry.kind != NOTE {
                    continue;
                }
                let Some(id) = entry.doc_id() else { continue };
                if docs.contains(&id) || pending.contains(&id) {
                    continue;
                }
                match self.creator(&id) {
                    Some(creator) if holder.admits(&creator) => {
                        docs.insert(id.clone());
                        if entry.kind == FOLDER {
                            folders.push(id);
                        } else {
                            notes.push(id);
                        }
                    }
                    Some(creator) => tracing::warn!(
                        workspace = %root, doc = %id, %holder, creator = %creator.did,
                        "ignoring a link to a document its workspace does not admit"
                    ),
                    None => {
                        pending.insert(id);
                    }
                }
            }
        }

        let mut guard = self.0.reach.write().unwrap();
        let index = &mut *guard;
        let Some(workspace) = index.workspaces.get_mut(root) else {
            return;
        };

        for gone in workspace.docs.difference(&docs) {
            if index.doc_to_root.get(gone) == Some(root) {
                index.doc_to_root.remove(gone);
            }
        }
        for doc in &docs {
            index.doc_to_root.insert(doc.clone(), root.clone());
        }
        workspace.watchers.retain(|doc, watcher| {
            let keep = docs.contains(doc) && !watcher.is_finished();
            if !keep {
                watcher.abort();
            }
            keep
        });
        for (folder, (handle, changes)) in loaded {
            workspace.watchers.entry(folder).or_insert_with(|| {
                tokio::spawn(self.clone().watch(root.clone(), handle, changes, true))
            });
        }
        workspace.notes = Some(notes.len());
        for note in notes {
            workspace
                .watchers
                .entry(note.clone())
                .or_insert_with(|| tokio::spawn(self.clone().watch_note(root.clone(), note)));
        }

        // A creator recorded while this walk was running found nothing waiting
        // for it. Walk again rather than leave the link pending for good.
        let creators = self.0.creators.read().unwrap();
        let learned = pending.iter().any(|doc| creators.contains_key(doc));
        drop(creators);

        workspace.docs = docs;
        workspace.pending = pending;

        // A folder with a creator row and no content yet: its first frame has
        // been seen and the rest is still arriving. Look again shortly, a
        // bounded number of times, because nothing else will prompt it.
        if missing_folder && workspace.load_retries < MAX_LOAD_RETRIES {
            workspace.load_retries += 1;
            wake.notify_one();
        } else if !missing_folder {
            workspace.load_retries = 0;
        }
        if learned {
            wake.notify_one();
        }
    }

    /// Note every change to one document, and for a folder ask for a rebuild.
    async fn watch(
        self,
        root: DocumentId,
        // Held so the document stays loaded for as long as it is watched.
        _handle: DocHandle,
        changes: impl futures::Stream,
        is_folder: bool,
    ) {
        futures::pin_mut!(changes);
        while changes.next().await.is_some() {
            let mut index = self.0.reach.write().unwrap();
            let Some(workspace) = index.workspaces.get_mut(&root) else {
                return;
            };
            workspace.last_change = Some(Utc::now());
            workspace.unsaved = true;
            if is_folder {
                workspace.wake.notify_one();
            }
        }
    }

    async fn watch_note(self, root: DocumentId, note: DocumentId) {
        // A note that will not load is tried again on the workspace's next rebuild.
        if let Some(handle) = self.open(&note).await {
            let changes = handle.changes();
            self.watch(root, handle, changes, false).await;
        }
    }

    /// Write `last_change_at` for the workspaces that changed, once a minute.
    pub(crate) fn start_last_change_flush(&self) {
        let authz = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(LAST_CHANGE_FLUSH).await;
                let changed: Vec<_> = authz
                    .0
                    .reach
                    .write()
                    .unwrap()
                    .workspaces
                    .iter_mut()
                    .filter(|(_, workspace)| workspace.unsaved)
                    .map(|(root, workspace)| {
                        workspace.unsaved = false;
                        (root.to_string(), workspace.last_change)
                    })
                    .collect();
                for (root, at) in changed {
                    let saved = sqlx::query(
                        "UPDATE workspaces SET last_change_at = $1 WHERE root_doc_id = $2",
                    )
                    .bind(at)
                    .bind(&root)
                    .execute(&authz.0.pool)
                    .await;
                    if let Err(e) = saved {
                        tracing::warn!(workspace = %root, error = %e, "could not save last change");
                    }
                }
            }
        });
    }
}
