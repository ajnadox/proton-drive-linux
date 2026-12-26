//! Keeping pinned files on this computer after they were pinned.
//!
//! A pin downloads a file once. Nothing downloaded it again afterwards: a
//! change from another device deleted the cached copy, a file added to a
//! pinned folder elsewhere was never fetched, and a download that failed while
//! the link was down stayed failed. Each of those left a file listed as kept
//! offline that the next read downloaded, and that could not be read at all
//! without a network (`docs/BUGS.md` B282).
//!
//! The keeper is one thread that checks pins again and downloads what is
//! missing or stale: every pin when the daemon starts and when the link comes
//! back, and the pins a batch of remote events touched once the batch is
//! applied. A remote change no longer deletes a pinned file's copy. The copy
//! is stored under the revision's `(mtime, size)`, so a read of a newer
//! revision does not take it, and the keeper replaces it once the new one is
//! downloaded.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use proton_drive_rs::NodeKind;
use proton_drive_rs::proton_sdk::ids::NodeUid;
use tracing::{debug, info, warn};

use std::sync::Arc;

use fuser::Errno;
use parking_lot::Mutex;
use pdfs_core::shutdown::Shutdown;
use pdfs_core::{CoreError, CoreResult};
use pdfs_store::cache::ContentCache;

use super::link::Link;
use super::transfers::TransferRegistry;
use super::{Core, is_local_uid, node_size, parse_uid};

/// How often the keeper looks for work.
const KEEPER_TICK: Duration = Duration::from_secs(1);
/// The first wait before a check that could not download everything is tried
/// again. It doubles on every failure, up to [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(30 * 60);
/// How many folders up from a pinned node the keeper looks for one it knows.
const MAX_DEPTH: usize = 256;

/// What the keeper owes a check.
#[derive(Debug, Default)]
pub(crate) struct PinWork {
    /// Every pin.
    all: bool,
    /// The pinned files and folders named here. A folder is checked whole.
    nodes: HashSet<NodeUid>,
}

impl PinWork {
    fn is_empty(&self) -> bool {
        !self.all && self.nodes.is_empty()
    }

    fn merge(&mut self, other: PinWork) {
        self.all |= other.all;
        self.nodes.extend(other.nodes);
    }
}

/// A file a pin keeps, as the tree knows it now.
pub(crate) struct KeptFile {
    pub(crate) uid: NodeUid,
    pub(crate) name: String,
    pub(crate) mtime: i64,
    pub(crate) size: u64,
}

/// What the pin keeper needs from the tree.
pub(crate) trait KeeperHost: Send + Sync {
    /// Where `uid` is in the tree: its inode, its parent's, and whether it is
    /// a folder.
    fn locate(&self, uid: &NodeUid) -> Option<(u64, u64, bool)>;
    /// The folder each of `uids` is in on Drive. Without a node that is gone,
    /// in the trash, or at the top.
    fn remote_parents(&self, uids: &[NodeUid]) -> CoreResult<HashMap<NodeUid, NodeUid>>;
    /// Every file under the folder at `ino`, listing what is not listed yet.
    fn pin_subtree_files(&self, ino: u64) -> CoreResult<Vec<u64>>;
    /// List the folder at `ino` again if its listing was dropped.
    fn ensure_children(&self, ino: u64) -> Result<(), Errno>;
    /// The file at `ino`, as a pin keeps it. See [`Core::kept_file`].
    fn kept_file(&self, ino: u64) -> Option<KeptFile>;
    /// Download a pinned file and keep it.
    fn fetch_pinned(&self, uid: &NodeUid, name: &str, mtime: i64, size: u64) -> CoreResult<()>;
}

impl KeeperHost for Core {
    fn locate(&self, uid: &NodeUid) -> Option<(u64, u64, bool)> {
        let st = self.state();
        st.by_uid.get(uid).and_then(|&ino| {
            let e = st.entries.get(&ino)?;
            Some((ino, e.parent, e.node.is_folder()))
        })
    }

    fn remote_parents(&self, uids: &[NodeUid]) -> CoreResult<HashMap<NodeUid, NodeUid>> {
        let nodes = self
            .rt
            .block_on(self.drive.enumerate_nodes(uids))
            .map_err(|e| CoreError::from_api(&e, "find the folders of kept files"))?;
        Ok(nodes
            .into_iter()
            .filter(|node| !node.trashed)
            .filter_map(|node| Some((node.uid, node.parent_uid?)))
            .collect())
    }

    fn pin_subtree_files(&self, ino: u64) -> CoreResult<Vec<u64>> {
        Core::pin_subtree_files(self, ino)
    }

    fn ensure_children(&self, ino: u64) -> Result<(), Errno> {
        Core::ensure_children(self, ino)
    }

    fn kept_file(&self, ino: u64) -> Option<KeptFile> {
        Core::kept_file(self, ino)
    }

    fn fetch_pinned(&self, uid: &NodeUid, name: &str, mtime: i64, size: u64) -> CoreResult<()> {
        Core::fetch_pinned(self, uid, name, mtime, size)
    }
}

/// Checks pins again and downloads what is missing or stale (the module
/// documentation says when). Holds the content cache, the transfer list, the
/// link, the stop signal and the queue of work; it reaches the tree through
/// [`KeeperHost`].
pub(crate) struct PinKeeper {
    cache: Arc<ContentCache>,
    transfers: Arc<TransferRegistry>,
    link: Arc<Link>,
    shutdown: Arc<Shutdown>,
    work: Arc<Mutex<PinWork>>,
    host: Arc<dyn KeeperHost>,
}

impl PinKeeper {
    /// The keeper's loop, until the daemon stops. Starts with a check of every
    /// pin, which catches up on whatever changed while the daemon was down.
    ///
    /// Work that failed waits out a backoff of its own. New work does not wait
    /// for it, so a file that keeps failing does not hold up the next change.
    pub(crate) fn run(&self) {
        self.work.lock().all = true;
        let mut backlog = PinWork::default();
        let mut backlog_due = Instant::now();
        let mut retry = RETRY_FIRST;
        while self.shutdown.sleep(KEEPER_TICK) {
            if !self.link.is_online() {
                continue;
            }
            let mut work = std::mem::take(&mut *self.work.lock());
            let retrying = !backlog.is_empty() && Instant::now() >= backlog_due;
            if retrying {
                work.merge(std::mem::take(&mut backlog));
            }
            if work.is_empty() {
                continue;
            }
            let failed = pdfs_sched::jobs::JOBS.run("pin-keeper", || self.keep_pins(&work));
            if failed.is_empty() {
                if retrying {
                    retry = RETRY_FIRST;
                }
                continue;
            }
            backlog.merge(failed);
            backlog_due = Instant::now() + retry;
            retry = (retry * 2).min(RETRY_MAX);
        }
    }

    /// Where the pinned node `uid` is in the tree. The tree holds only what was
    /// listed, so on a computer that took its pins from another one's backup
    /// the folders down to the node are listed first. `None` for a node that
    /// is gone, or in no folder mounted here. `parents` is what
    /// [`parents_of`] found; a node it does not have is asked for.
    fn find(&self, uid: &NodeUid, parents: &Parents) -> CoreResult<Option<(u64, u64, bool)>> {
        let mut below = Vec::new();
        let mut at = uid.clone();
        let mut found = loop {
            if let Some(found) = self.host.locate(&at) {
                break found;
            }
            if is_local_uid(&at) || below.len() >= MAX_DEPTH || self.shutdown.is_stopping() {
                return Ok(None);
            }
            let parent = match parents.get(&at) {
                Some(parent) => parent.clone(),
                None => self
                    .host
                    .remote_parents(std::slice::from_ref(&at))?
                    .remove(&at),
            };
            let Some(parent) = parent else {
                return Ok(None);
            };
            below.push(std::mem::replace(&mut at, parent));
        };
        while let Some(next) = below.pop() {
            self.host
                .ensure_children(found.0)
                .map_err(|e| CoreError::internal(format!("list a folder: {e:?}")))?;
            match self.host.locate(&next) {
                Some(child) => found = child,
                None => return Ok(None),
            }
        }
        Ok(Some(found))
    }

    /// Download every file `work` covers whose cached copy is missing or
    /// stale. Returns what could not be checked or downloaded.
    fn keep_pins(&self, work: &PinWork) -> PinWork {
        let mut failed = PinWork::default();
        let roots: Vec<NodeUid> = if work.all {
            self.cache
                .list_pins()
                .iter()
                .filter_map(|pin| parse_uid(&pin.uid))
                .chain(work.nodes.iter().cloned())
                .collect()
        } else {
            work.nodes.iter().cloned().collect()
        };
        let pinned = roots.iter().filter(|uid| self.cache.is_pinned(uid));
        let parents = parents_of(&*self.host, &self.shutdown, pinned.cloned().collect());
        let mut seen: HashSet<u64> = HashSet::new();
        let mut files: Vec<u64> = Vec::new();
        for uid in roots {
            if self.shutdown.is_stopping() {
                return failed;
            }
            if !self.cache.is_pinned(&uid) {
                continue;
            }
            let (ino, parent, is_folder) = match self.find(&uid, &parents) {
                Ok(Some(found)) => found,
                Ok(None) => {
                    debug!(%uid, "pin keeper: pinned node is gone or in no mounted folder");
                    continue;
                }
                Err(e) => {
                    warn!(%uid, error = %e, "pin keeper: finding a pinned node failed");
                    failed.nodes.insert(uid);
                    continue;
                }
            };
            if is_folder {
                match self.host.pin_subtree_files(ino) {
                    Ok(inos) => files.extend(inos.into_iter().filter(|i| seen.insert(*i))),
                    Err(e) => {
                        warn!(%uid, error = %e, "pin keeper: listing a kept folder failed");
                        failed.nodes.insert(uid);
                    }
                }
                continue;
            }
            // An event about this file dropped its parent's listing. Listing
            // it again brings the file's entry up to the revision Drive has
            // now, which is what the cached copy is checked against.
            if !work.all
                && parent != ino
                && let Err(e) = self.host.ensure_children(parent)
            {
                warn!(%uid, error = ?e, "pin keeper: listing a kept file's folder failed");
                failed.nodes.insert(uid);
                continue;
            }
            if seen.insert(ino) {
                files.push(ino);
            }
        }

        let stale: Vec<KeptFile> = files
            .into_iter()
            .filter_map(|ino| self.host.kept_file(ino))
            .filter(|f| !self.cache.is_cached(&f.uid, f.mtime, f.size))
            .collect();
        if stale.is_empty() {
            return failed;
        }
        let job = self.transfers.begin_job("Updating files kept offline");
        job.set_total(stale.len() as u64);
        let (mut fetched, mut failures) = (0usize, 0usize);
        for file in stale {
            if self.shutdown.is_stopping() {
                break;
            }
            // Unpinned while the check ran.
            if !self.cache.is_pinned(&file.uid) {
                job.step();
                continue;
            }
            job.detail(file.name.clone());
            match self
                .host
                .fetch_pinned(&file.uid, &file.name, file.mtime, file.size)
            {
                Ok(()) => fetched += 1,
                Err(e) => {
                    warn!(uid = %file.uid, error = %e, "pin keeper: download failed");
                    failed.nodes.insert(file.uid);
                    failures += 1;
                }
            }
            job.step();
        }
        info!(
            fetched,
            failed = failures,
            "pin keeper: brought files kept offline up to date"
        );
        failed
    }
}

/// The folder a node is in on Drive, or `None` for one that is gone, in the
/// trash, or at the top.
type Parents = HashMap<NodeUid, Option<NodeUid>>;

/// The folders on Drive above those of `uids` that are not in the tree, up to
/// the first one that is.
///
/// Asked for a level at a time. A pin stays when its on-demand folder is
/// removed or becomes a mirror, so there can be hundreds in no folder mounted
/// here, and asked for one by one each cost a request per folder above it, at
/// every full check. What cannot be read is left out.
fn parents_of(host: &dyn KeeperHost, shutdown: &Shutdown, uids: HashSet<NodeUid>) -> Parents {
    let mut parents = Parents::new();
    let mut level = uids;
    for _ in 0..MAX_DEPTH {
        level.retain(|uid| {
            !is_local_uid(uid) && !parents.contains_key(uid) && host.locate(uid).is_none()
        });
        if level.is_empty() || shutdown.is_stopping() {
            break;
        }
        let asked: Vec<NodeUid> = level.drain().collect();
        let mut found = match host.remote_parents(&asked) {
            Ok(found) => found,
            Err(e) => {
                debug!(nodes = asked.len(), error = %e, "pin keeper: finding folders failed");
                break;
            }
        };
        for uid in asked {
            let parent = found.remove(&uid);
            level.extend(parent.clone());
            parents.insert(uid, parent);
        }
    }
    parents
}

impl Core {
    /// The pin keeper, with this daemon as its host.
    pub(crate) fn pin_keeper(&self) -> PinKeeper {
        PinKeeper {
            cache: self.cache.clone(),
            transfers: self.transfers.clone(),
            link: self.link.clone(),
            shutdown: self.shutdown.clone(),
            work: self.pin_work.clone(),
            host: Arc::new(self.clone()),
        }
    }

    /// Have the keeper check every pin.
    pub(crate) fn recheck_all_pins(&self) {
        self.pin_work.lock().all = true;
    }

    /// Have the keeper check the pinned file or folder `uid`.
    pub(crate) fn recheck_pinned(&self, uid: &NodeUid) {
        self.pin_work.lock().nodes.insert(uid.clone());
    }

    /// The file at `ino`, as a pin keeps it. `None` for a folder, a file this
    /// daemon still owes an upload for, or a file whose real size cannot be
    /// read.
    ///
    /// A queued write is ahead of Drive. Downloading Drive's revision would
    /// cache what the write replaces, and the drain keeps the uploaded bytes
    /// of a pinned file once they land.
    ///
    /// A listing carries the ciphertext size until its size upgrade lands
    /// (B12). Stored under that size, the copy never matched the plaintext it
    /// holds, so every read downloaded the file again and every check
    /// downloaded it once more.
    pub(crate) fn kept_file(&self, ino: u64) -> Option<KeptFile> {
        let (uid, name, mtime, size, provisional) = {
            let st = self.state();
            let e = st.entries.get(&ino)?;
            let NodeKind::File { claimed_size, .. } = &e.node.kind else {
                return None;
            };
            (
                e.uid.clone(),
                e.node.name.clone(),
                e.node.modification_time,
                node_size(&e.node),
                claimed_size.is_none(),
            )
        };
        if is_local_uid(&uid) || self.writes.is_queued(&uid) {
            return None;
        }
        let size = match provisional {
            true => self.resolve_provisional_size(ino, &uid)?,
            false => size,
        };
        Some(KeptFile {
            uid,
            name,
            mtime,
            size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_that_failed_keeps_every_node_and_the_full_check() {
        let mut backlog = PinWork::default();
        assert!(backlog.is_empty());
        let uid = parse_uid("vol~a").unwrap();
        backlog.merge(PinWork {
            all: false,
            nodes: HashSet::from([uid.clone()]),
        });
        backlog.merge(PinWork {
            all: true,
            nodes: HashSet::from([uid.clone()]),
        });
        assert!(backlog.all);
        assert_eq!(backlog.nodes.len(), 1);
        assert!(!backlog.is_empty());
    }

    /// A Drive of `parents`, of which only `mounted` is in the tree. It counts
    /// the requests.
    struct Folders {
        parents: HashMap<NodeUid, NodeUid>,
        mounted: NodeUid,
        asked: Mutex<Vec<usize>>,
        broken: bool,
    }

    impl KeeperHost for Folders {
        fn locate(&self, uid: &NodeUid) -> Option<(u64, u64, bool)> {
            (*uid == self.mounted).then_some((1, 1, true))
        }

        fn remote_parents(&self, uids: &[NodeUid]) -> CoreResult<HashMap<NodeUid, NodeUid>> {
            self.asked.lock().push(uids.len());
            if self.broken {
                return Err(CoreError::internal("no answer"));
            }
            let parent = |uid: &NodeUid| Some((uid.clone(), self.parents.get(uid)?.clone()));
            Ok(uids.iter().filter_map(parent).collect())
        }

        fn pin_subtree_files(&self, _: u64) -> CoreResult<Vec<u64>> {
            unreachable!()
        }

        fn ensure_children(&self, _: u64) -> Result<(), Errno> {
            unreachable!()
        }

        fn kept_file(&self, _: u64) -> Option<KeptFile> {
            unreachable!()
        }

        fn fetch_pinned(&self, _: &NodeUid, _: &str, _: i64, _: u64) -> CoreResult<()> {
            unreachable!()
        }
    }

    #[test]
    fn the_folders_of_many_pins_are_asked_for_a_level_at_a_time() {
        let uid = |name: &str| parse_uid(&format!("vol~{name}")).unwrap();
        // 300 pinned files in a folder that is not mounted, and one in a
        // folder below the mounted one.
        let mut folders = Folders {
            parents: HashMap::from([
                (uid("album"), uid("removed")),
                (uid("removed"), uid("computer")),
                (uid("plan"), uid("work")),
                (uid("work"), uid("root")),
                (uid("root"), uid("above")),
            ]),
            mounted: uid("root"),
            asked: Mutex::default(),
            broken: false,
        };
        let photos: Vec<NodeUid> = (0..300).map(|n| uid(&format!("photo{n}"))).collect();
        for photo in &photos {
            folders.parents.insert(photo.clone(), uid("album"));
        }
        let pins = || photos.iter().cloned().chain([uid("plan")]).collect();
        let shutdown = Shutdown::default();

        let parents = parents_of(&folders, &shutdown, pins());
        assert_eq!(*folders.asked.lock(), [301, 2, 1, 1]);
        assert_eq!(parents[&photos[7]], Some(uid("album")));
        assert_eq!(parents[&uid("computer")], None, "the top of its share");
        assert_eq!(parents[&uid("work")], Some(uid("root")));
        assert!(!parents.contains_key(&uid("root")), "it is in the tree");

        // Without an answer the pins are looked for one by one, and those that
        // fail are tried again later.
        folders.broken = true;
        assert!(parents_of(&folders, &shutdown, pins()).is_empty());
    }
}
