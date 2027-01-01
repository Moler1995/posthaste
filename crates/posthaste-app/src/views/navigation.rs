//! Cached sidebar navigation rows.
//!
//! `sidebar::render` runs on every frame, but the collections tree, the
//! filtered history, and each entry's linked request change only when the
//! workspace mutates, the search or an expansion moves, or a history entry
//! arrives. This module owns that work behind one cache key, so a repaint
//! rebuilds nothing.
//!
//! The rows are owned display data. The sidebar builds elements from them
//! while holding the cache, so painting needs no `Tree` and no
//! `&LoadedCollection`. A history row keeps its index into
//! `HistoryState::entries`, valid for the generation the cache was built at,
//! so the view never searches for an entry by id.
//!
//! `SidebarRows` is the flat index the collection tree's uniform list walks.
//! It is derived here, beside the collections it comes from, so a repaint only
//! clones an `Rc`: neither the tree nor the index is rebuilt. The model also
//! owns both scroll handles (the tree's uniform list and history's
//! variable-height list) so the cache, the rows, and the scroll positions live
//! in one place.
//!
//! Filter-independent search inputs and sibling order are cached per collection
//! and keyed by the workspace navigation generation, so typing a filter reuses
//! the lowercase forms and the sorted tree instead of rebuilding them.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::{ListAlignment, ListState, Pixels, UniformListScrollHandle, px};
use posthaste_core::history::HistoryId;
use posthaste_core::model::{FolderId, HttpMethod, RequestId, RequestProtocol};
use posthaste_core::storage::LoadedCollection;

use crate::app::AppState;
use crate::views::tree::{Reveal, RevealedItem};

/// Extra space above and below the history viewport that the list may measure.
const HISTORY_LIST_OVERDRAW: Pixels = px(240.);

/// One request row, owned so it outlives the tree that produced it.
#[derive(Clone, Debug)]
pub(crate) struct NavRequest {
    pub id: RequestId,
    pub name: String,
    pub protocol: RequestProtocol,
    pub method: HttpMethod,
    /// Distance from the collection row: `1` for a direct child.
    pub depth: usize,
}

/// One folder row, owned so it outlives the tree that produced it.
#[derive(Clone, Debug)]
pub(crate) struct NavFolder {
    pub id: FolderId,
    pub name: String,
    pub depth: usize,
    pub expanded: bool,
    /// Whether expanding the folder would reveal anything.
    pub has_children: bool,
    /// Recursive request count, shown only on a collapsed folder that has any.
    pub request_count: Option<usize>,
}

/// One row under a collection.
#[derive(Clone, Debug)]
pub(crate) enum NavRow {
    Folder(NavFolder),
    Request(NavRequest),
}

/// One collection as the sidebar shows it for the current search.
#[derive(Clone, Debug)]
pub(crate) struct NavCollection {
    pub slug: String,
    pub name: String,
    /// Every request in the collection, open or not.
    pub request_count: usize,
    /// Whether the collection branch is open in this frame.
    pub expanded: bool,
    /// The rows under an open branch. A collapsed branch is never painted, so
    /// its rows are not stored.
    pub rows: Vec<NavRow>,
}

/// The pre-lowercased search inputs of one folder.
struct FolderSearchKey {
    name: String,
    id: String,
}

/// The pre-lowercased search inputs of one request.
struct RequestSearchKey {
    name: String,
    url: String,
    method: String,
}

/// One collection's filter-independent tree structure and search keys.
///
/// Built once per navigation generation: sibling order and recursive counts
/// match [`crate::views::tree::Tree`] exactly, and every search string is the
/// same `to_lowercase` output the tree's match pass would compute.
struct CollectionSearch {
    name: String,
    id: String,
    /// Aligned with `LoadedCollection::collection.folders`.
    folders: Vec<FolderSearchKey>,
    /// Aligned with `LoadedCollection::requests`.
    requests: Vec<RequestSearchKey>,
    /// Folder indices by parent, in sibling order.
    folder_order: HashMap<Option<FolderId>, Vec<usize>>,
    /// Request indices by folder, in sibling order.
    request_order: HashMap<Option<FolderId>, Vec<usize>>,
    folder_indices: HashMap<FolderId, usize>,
    request_indices: HashMap<RequestId, usize>,
    parents: HashMap<FolderId, Option<FolderId>>,
    counts: HashMap<FolderId, usize>,
    has_children: HashMap<FolderId, bool>,
}

impl CollectionSearch {
    fn new(entry: &LoadedCollection) -> Self {
        let folders: Vec<FolderSearchKey> = entry
            .collection
            .folders
            .iter()
            .map(|folder| FolderSearchKey {
                name: folder.name.to_lowercase(),
                id: folder.id.to_string().to_lowercase(),
            })
            .collect();
        let requests: Vec<RequestSearchKey> = entry
            .requests
            .iter()
            .map(|request| {
                let url = request.search_url();
                RequestSearchKey {
                    name: request.name().to_lowercase(),
                    url: url.to_lowercase(),
                    method: request.method().as_str().to_lowercase(),
                }
            })
            .collect();

        let mut folder_order: HashMap<Option<FolderId>, Vec<usize>> = HashMap::new();
        let mut folder_indices = HashMap::new();
        let mut parents = HashMap::new();
        for (index, folder) in entry.collection.folders.iter().enumerate() {
            folder_order
                .entry(folder.parent_id)
                .or_default()
                .push(index);
            folder_indices.insert(folder.id, index);
            parents.insert(folder.id, folder.parent_id);
        }
        for indices in folder_order.values_mut() {
            indices.sort_by(|&a, &b| {
                folders[a].name.cmp(&folders[b].name).then_with(|| {
                    entry.collection.folders[a]
                        .id
                        .cmp(&entry.collection.folders[b].id)
                })
            });
        }

        let mut request_order: HashMap<Option<FolderId>, Vec<usize>> = HashMap::new();
        let mut request_indices = HashMap::new();
        for (index, request) in entry.requests.iter().enumerate() {
            request_order
                .entry(request.folder_id())
                .or_default()
                .push(index);
            request_indices.insert(request.id(), index);
        }
        for indices in request_order.values_mut() {
            indices.sort_by(|&a, &b| {
                requests[a]
                    .name
                    .cmp(&requests[b].name)
                    .then_with(|| entry.requests[a].id().cmp(&entry.requests[b].id()))
            });
        }

        let folder_ids: Vec<FolderId> = entry
            .collection
            .folders
            .iter()
            .map(|folder| folder.id)
            .collect();
        let mut counts = HashMap::new();
        let mut visiting = HashSet::new();
        for folder in &entry.collection.folders {
            count_folder(
                folder.id,
                &folder_ids,
                &folder_order,
                &request_order,
                &mut counts,
                &mut visiting,
            );
        }

        let mut has_children = HashMap::new();
        for folder in &entry.collection.folders {
            let id = Some(folder.id);
            let has = folder_order
                .get(&id)
                .is_some_and(|children| !children.is_empty())
                || request_order
                    .get(&id)
                    .is_some_and(|requests| !requests.is_empty());
            has_children.insert(folder.id, has);
        }

        Self {
            name: entry.collection.name.to_lowercase(),
            id: entry.collection.id.to_lowercase(),
            folders,
            requests,
            folder_order,
            request_order,
            folder_indices,
            request_indices,
            parents,
            counts,
            has_children,
        }
    }

    fn matches_collection(&self, filter: &str) -> bool {
        self.name.contains(filter) || self.id.contains(filter)
    }

    /// One collection's visible rows, matching
    /// [`crate::views::tree::visible_collections`] for the same inputs.
    fn visible(
        &self,
        entry: &LoadedCollection,
        filter: &str,
        collection_expanded: bool,
        expanded_folder: &impl Fn(FolderId) -> bool,
        reveal: Option<&Reveal>,
    ) -> Option<NavCollection> {
        let nav = |expanded: bool, rows: Vec<NavRow>| NavCollection {
            slug: entry.collection.id.clone(),
            name: entry.collection.name.clone(),
            request_count: entry.requests.len(),
            expanded,
            rows,
        };

        if filter.is_empty() {
            let rows = if collection_expanded {
                self.full_rows(entry, &|index| {
                    expanded_folder(entry.collection.folders[index].id)
                })
            } else {
                Vec::new()
            };
            return Some(nav(collection_expanded, rows));
        }

        if self.matches_collection(filter) {
            return Some(nav(true, self.full_rows(entry, &|_| true)));
        }

        let (folders, requests, forced) = self.filtered_selection(entry, filter, reveal);
        let rows = self.filtered_rows(entry, &folders, &requests, &forced);
        let revealed_collection = reveal.is_some_and(|reveal| {
            reveal.slug == entry.collection.id && matches!(reveal.item, RevealedItem::Collection)
        });
        if rows.is_empty() && !revealed_collection {
            return None;
        }
        Some(nav(!rows.is_empty(), rows))
    }

    /// The full tree, flattened in render order.
    fn full_rows(
        &self,
        entry: &LoadedCollection,
        folder_expanded: &impl Fn(usize) -> bool,
    ) -> Vec<NavRow> {
        let mut rows = Vec::new();
        let mut visited = HashSet::new();
        self.push_rows(
            entry,
            None,
            1,
            &|_| true,
            &|index| folder_expanded(index),
            &|_| true,
            &mut visited,
            &mut rows,
        );
        rows
    }

    /// The rows for the folders and requests a search keeps.
    fn filtered_rows(
        &self,
        entry: &LoadedCollection,
        folders: &HashSet<FolderId>,
        requests: &HashSet<RequestId>,
        expanded: &HashSet<FolderId>,
    ) -> Vec<NavRow> {
        let mut rows = Vec::new();
        let mut visited = HashSet::new();
        self.push_rows(
            entry,
            None,
            1,
            &|index| folders.contains(&entry.collection.folders[index].id),
            &|index| expanded.contains(&entry.collection.folders[index].id),
            &|index| requests.contains(&entry.requests[index].id()),
            &mut visited,
            &mut rows,
        );
        rows
    }

    /// Pushes one level of the tree: matching folders first, then requests.
    #[allow(clippy::too_many_arguments)]
    fn push_rows(
        &self,
        entry: &LoadedCollection,
        parent_id: Option<FolderId>,
        depth: usize,
        shows_folder: &impl Fn(usize) -> bool,
        folder_expanded: &impl Fn(usize) -> bool,
        shows_request: &impl Fn(usize) -> bool,
        visited: &mut HashSet<FolderId>,
        rows: &mut Vec<NavRow>,
    ) {
        if let Some(indices) = self.folder_order.get(&parent_id) {
            for &index in indices {
                let folder = &entry.collection.folders[index];
                if !shows_folder(index) {
                    continue;
                }
                // Load validation removes cycles, but the walk must stay finite
                // even for hand-built data.
                if !visited.insert(folder.id) {
                    continue;
                }
                let expanded = folder_expanded(index);
                let count = self.counts.get(&folder.id).copied().unwrap_or(0);
                rows.push(NavRow::Folder(NavFolder {
                    id: folder.id,
                    name: folder.name.clone(),
                    depth,
                    expanded,
                    has_children: self.has_children.get(&folder.id).copied().unwrap_or(false),
                    request_count: (!expanded && count > 0).then_some(count),
                }));
                if expanded {
                    self.push_rows(
                        entry,
                        Some(folder.id),
                        depth + 1,
                        shows_folder,
                        folder_expanded,
                        shows_request,
                        visited,
                        rows,
                    );
                }
            }
        }
        if let Some(indices) = self.request_order.get(&parent_id) {
            for &index in indices {
                if !shows_request(index) {
                    continue;
                }
                let request = &entry.requests[index];
                rows.push(NavRow::Request(NavRequest {
                    id: request.id(),
                    name: request.name().to_owned(),
                    protocol: request.protocol(),
                    method: request.method(),
                    depth,
                }));
            }
        }
    }

    /// The folder and request sets an active search keeps, plus the folders
    /// forced open so a matched descendant stays reachable.
    fn filtered_selection(
        &self,
        entry: &LoadedCollection,
        filter: &str,
        reveal: Option<&Reveal>,
    ) -> (HashSet<FolderId>, HashSet<RequestId>, HashSet<FolderId>) {
        let mut folders = HashSet::new();
        let mut requests = HashSet::new();
        let mut expanded = HashSet::new();

        // A folder match keeps the folder, its ancestors, and its whole
        // subtree.
        for (index, key) in self.folders.iter().enumerate() {
            if key.name.contains(filter) || key.id.contains(filter) {
                let id = entry.collection.folders[index].id;
                self.mark_subtree(entry, id, &mut folders, &mut requests, &mut expanded);
            }
        }

        // A request match keeps the request and its ancestor chain only.
        for (index, key) in self.requests.iter().enumerate() {
            if key.name.contains(filter) || key.url.contains(filter) || key.method.contains(filter)
            {
                let request = &entry.requests[index];
                requests.insert(request.id());
                if let Some(folder_id) = request.folder_id() {
                    folders.insert(folder_id);
                    expanded.insert(folder_id);
                    self.mark_ancestors(folder_id, &mut folders, &mut expanded);
                }
            }
        }

        // A revealed item stays visible with its ancestor chain, whatever the
        // filter says.
        if let Some(reveal) = reveal.filter(|reveal| reveal.slug == entry.collection.id) {
            match reveal.item {
                RevealedItem::Folder(id) => {
                    if self.folder_indices.contains_key(&id) {
                        folders.insert(id);
                        self.mark_ancestors(id, &mut folders, &mut expanded);
                    }
                }
                RevealedItem::Request(id) => {
                    if let Some(&index) = self.request_indices.get(&id) {
                        let request = &entry.requests[index];
                        requests.insert(id);
                        if let Some(folder_id) = request.folder_id() {
                            folders.insert(folder_id);
                            expanded.insert(folder_id);
                            self.mark_ancestors(folder_id, &mut folders, &mut expanded);
                        }
                    }
                }
                RevealedItem::Collection => {}
            }
        }

        (folders, requests, expanded)
    }

    /// Includes `id`, every descendant folder, and every request in the
    /// subtree. Every included folder opens so the whole subtree renders.
    fn mark_subtree(
        &self,
        entry: &LoadedCollection,
        id: FolderId,
        folders: &mut HashSet<FolderId>,
        requests: &mut HashSet<RequestId>,
        expanded: &mut HashSet<FolderId>,
    ) {
        self.mark_ancestors(id, folders, expanded);
        self.mark_descendants(entry, id, folders, requests, expanded);
    }

    fn mark_descendants(
        &self,
        entry: &LoadedCollection,
        id: FolderId,
        folders: &mut HashSet<FolderId>,
        requests: &mut HashSet<RequestId>,
        expanded: &mut HashSet<FolderId>,
    ) {
        folders.insert(id);
        expanded.insert(id);
        if let Some(children) = self.folder_order.get(&Some(id)) {
            for &index in children {
                self.mark_descendants(
                    entry,
                    entry.collection.folders[index].id,
                    folders,
                    requests,
                    expanded,
                );
            }
        }
        if let Some(indices) = self.request_order.get(&Some(id)) {
            for &index in indices {
                requests.insert(entry.requests[index].id());
            }
        }
    }

    /// Includes every folder above `id` and forces it open. Stops on a repeat
    /// so a hand-built cycle cannot loop forever.
    fn mark_ancestors(
        &self,
        id: FolderId,
        folders: &mut HashSet<FolderId>,
        expanded: &mut HashSet<FolderId>,
    ) {
        let mut current = self.parents.get(&id).copied().flatten();
        while let Some(folder_id) = current {
            if !folders.insert(folder_id) {
                break;
            }
            expanded.insert(folder_id);
            current = self.parents.get(&folder_id).copied().flatten();
        }
    }
}

/// Recursive request counts for one folder, identical to the tree's
/// post-order walk.
fn count_folder(
    id: FolderId,
    folder_ids: &[FolderId],
    folder_order: &HashMap<Option<FolderId>, Vec<usize>>,
    request_order: &HashMap<Option<FolderId>, Vec<usize>>,
    counts: &mut HashMap<FolderId, usize>,
    visiting: &mut HashSet<FolderId>,
) -> usize {
    if let Some(count) = counts.get(&id) {
        return *count;
    }
    if !visiting.insert(id) {
        return 0;
    }
    let mut total = request_order.get(&Some(id)).map_or(0, Vec::len);
    if let Some(children) = folder_order.get(&Some(id)) {
        for &child in children {
            total += count_folder(
                folder_ids[child],
                folder_ids,
                folder_order,
                request_order,
                counts,
                visiting,
            );
        }
    }
    visiting.remove(&id);
    counts.insert(id, total);
    total
}

/// One indexed row of the collection tree.
///
/// The variant carries every display field the row builder needs, so the list
/// closure resolves only selection, rename, menu, move, and save state from
/// `AppState`. The empty-request and empty-folder rows are items; the
/// empty-collections and no-match blocks are not and stay outside the list.
#[derive(Clone, Debug)]
pub(crate) enum SidebarItem {
    Collection {
        slug: String,
        name: String,
        request_count: usize,
        expanded: bool,
    },
    Folder {
        slug: String,
        folder: NavFolder,
    },
    Request {
        slug: String,
        request: NavRequest,
    },
    EmptyRequests {
        slug: String,
    },
    EmptyFolder {
        slug: String,
        id: FolderId,
        depth: usize,
    },
}

impl SidebarItem {
    /// Whether `reveal` names this row.
    fn is_revealed_by(&self, reveal: &Reveal) -> bool {
        match self {
            SidebarItem::Collection { slug, .. } => {
                reveal.slug == *slug && reveal.item == RevealedItem::Collection
            }
            SidebarItem::Folder { slug, folder } => {
                reveal.slug == *slug && reveal.item == RevealedItem::Folder(folder.id)
            }
            SidebarItem::Request { slug, request } => {
                reveal.slug == *slug && reveal.item == RevealedItem::Request(request.id)
            }
            SidebarItem::EmptyRequests { .. } | SidebarItem::EmptyFolder { .. } => false,
        }
    }
}

/// The collection tree as one flat, ordered index.
#[derive(Default, Debug)]
pub(crate) struct SidebarRows {
    pub(crate) items: Vec<SidebarItem>,
}

impl SidebarRows {
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn item(&self, index: usize) -> Option<&SidebarItem> {
        self.items.get(index)
    }

    /// The index of the row `reveal` names, if the index holds it.
    pub(crate) fn index_of(&self, reveal: &Reveal) -> Option<usize> {
        self.items
            .iter()
            .position(|item| item.is_revealed_by(reveal))
    }

    /// Appends one collection and, when open, its child rows in paint order.
    fn push_collection(&mut self, collection: &NavCollection, show_empty_folders: bool) {
        self.items.push(SidebarItem::Collection {
            slug: collection.slug.clone(),
            name: collection.name.clone(),
            request_count: collection.request_count,
            expanded: collection.expanded,
        });
        if !collection.expanded {
            return;
        }
        if collection.rows.is_empty() {
            self.items.push(SidebarItem::EmptyRequests {
                slug: collection.slug.clone(),
            });
            return;
        }
        for row in &collection.rows {
            match row {
                NavRow::Folder(folder) => {
                    self.items.push(SidebarItem::Folder {
                        slug: collection.slug.clone(),
                        folder: folder.clone(),
                    });
                    // An expanded folder with nothing beneath it gets a quiet
                    // child row; it is suppressed while a search is active,
                    // where only the match itself should show.
                    if show_empty_folders && folder.expanded && !folder.has_children {
                        self.items.push(SidebarItem::EmptyFolder {
                            slug: collection.slug.clone(),
                            id: folder.id,
                            depth: folder.depth + 1,
                        });
                    }
                }
                NavRow::Request(request) => self.items.push(SidebarItem::Request {
                    slug: collection.slug.clone(),
                    request: request.clone(),
                }),
            }
        }
    }
}

/// The generation-keyed filter-independent cache.
#[derive(Default)]
struct NavigationSearch {
    generation: Option<u64>,
    collections: Vec<CollectionSearch>,
    /// Cache builds so far. Test-only, so a filter keystroke can prove it
    /// reuses the sorted structure instead of rebuilding it.
    #[cfg(test)]
    builds: u64,
}

impl NavigationSearch {
    fn ensure(&mut self, generation: u64, collections: &[LoadedCollection]) {
        if self.generation == Some(generation) {
            debug_assert_eq!(self.collections.len(), collections.len());
            return;
        }
        self.generation = Some(generation);
        self.collections = collections.iter().map(CollectionSearch::new).collect();
        #[cfg(test)]
        {
            self.builds += 1;
        }
    }

    fn visible_collections(
        &self,
        collections: &[LoadedCollection],
        filter: &str,
        expanded_collection: impl Fn(&str) -> bool,
        expanded_folder: impl Fn(FolderId) -> bool,
        reveal: Option<&Reveal>,
    ) -> Vec<NavCollection> {
        let mut visible = Vec::new();
        for (search, entry) in self.collections.iter().zip(collections) {
            let collection_expanded =
                filter.is_empty() && expanded_collection(entry.collection.id.as_str());
            if let Some(collection) =
                search.visible(entry, filter, collection_expanded, &expanded_folder, reveal)
            {
                visible.push(collection);
            }
        }
        visible
    }
}

/// One entry of the history list.
#[derive(Clone, Debug)]
pub(crate) struct NavHistoryRow {
    /// Index into `HistoryState::entries` at the cached generation.
    pub index: usize,
    /// The entry's identifier, so the list can reveal a selected row by index.
    pub id: HistoryId,
    /// The linked saved request's current name, when the entry links to one.
    pub linked_name: Option<String>,
}

/// Everything the cached model depends on. Equality of this key means the
/// rows are current.
#[derive(Clone, PartialEq, Eq)]
struct NavigationKey {
    /// Every workspace, history, environment, and variable change bumps it.
    generation: u64,
    active_environment: Option<String>,
    filter: String,
    /// Epoch of the stored collection and folder disclosure.
    expansion_epoch: u64,
    reveal: Option<Reveal>,
    reveal_generation: u64,
    show_collections: bool,
    show_history: bool,
}

/// The sidebar's cached rows, rebuilt only when [`NavigationKey`] moves.
pub(crate) struct NavigationModel {
    key: Option<NavigationKey>,
    /// Filter-independent search keys and sorted tree structure.
    search: NavigationSearch,
    collections: Vec<NavCollection>,
    /// Collections the section holds for the current filter, whether or not
    /// the section is open.
    collection_count: usize,
    /// The flat collection-tree index the uniform list walks.
    rows: Rc<SidebarRows>,
    /// The uniform list's scroll handle. Reveal scrolls it by row index.
    tree_scroll: UniformListScrollHandle,
    /// The matching history entries, shared with the history list closure.
    history: Rc<Vec<NavHistoryRow>>,
    /// The position of every shown history entry, so a reveal resolves by id.
    history_positions: HashMap<HistoryId, usize>,
    /// The variable-height history list.
    history_list: ListState,
    /// Entries the history section holds for the current filter, whether or
    /// not the section is open.
    history_count: usize,
    /// The reveal value and generation the tree last scrolled to, so a
    /// repaint does not move the list again while a fresh reveal of the same
    /// row still scrolls.
    revealed_tree: Cell<Option<(Reveal, u64)>>,
    /// The selected history entry the list last scrolled to.
    revealed_history: Cell<Option<HistoryId>>,
    /// Rows the sidebar's list builders constructed. Test-only readers compare
    /// deltas; construction itself stays free of index-walk work.
    rows_built: Rc<Cell<u64>>,
    /// Refreshes that walked the collections tree. Test-only, so a collapsed
    /// section can prove it does no tree work.
    #[cfg(test)]
    walks: u64,
    /// Refreshes that rebuilt the flat index. Test-only, so a repaint can
    /// prove it reads the cached index instead of walking the tree again.
    #[cfg(test)]
    index_builds: u64,
}

impl Default for NavigationModel {
    fn default() -> Self {
        Self {
            key: None,
            search: NavigationSearch::default(),
            collections: Vec::new(),
            collection_count: 0,
            rows: Rc::new(SidebarRows::default()),
            tree_scroll: UniformListScrollHandle::new(),
            history: Rc::from(Vec::new()),
            history_positions: HashMap::new(),
            // Measure every row once when the list is (re)built. Rows are
            // variable height, and a selected offscreen entry can only be
            // revealed exactly when every row's height is known. The one-time
            // measurement is bounded by history retention (default 500, max
            // 5000) and happens only on list (re)build; later repaints
            // construct only the visible window and its overdraw.
            history_list: ListState::new(0, ListAlignment::Top, HISTORY_LIST_OVERDRAW)
                .measure_all(),
            history_count: 0,
            revealed_tree: Cell::new(None),
            revealed_history: Cell::new(None),
            rows_built: Rc::new(Cell::new(0)),
            #[cfg(test)]
            walks: 0,
            #[cfg(test)]
            index_builds: 0,
        }
    }
}

impl NavigationModel {
    pub(crate) fn collection_count(&self) -> usize {
        self.collection_count
    }

    /// The flat collection-tree index. Cloning the handle is O(1), so a
    /// repaint never copies the rows.
    pub(crate) fn rows(&self) -> &Rc<SidebarRows> {
        &self.rows
    }

    pub(crate) fn tree_scroll(&self) -> UniformListScrollHandle {
        self.tree_scroll.clone()
    }

    pub(crate) fn history(&self) -> &[NavHistoryRow] {
        self.history.as_slice()
    }

    /// The matching history rows, shared with the list closure.
    pub(crate) fn history_rows(&self) -> Rc<Vec<NavHistoryRow>> {
        Rc::clone(&self.history)
    }

    pub(crate) fn history_scroll(&self) -> ListState {
        self.history_list.clone()
    }

    pub(crate) fn history_count(&self) -> usize {
        self.history_count
    }

    /// The counter the sidebar's row builders increment. Test-only readers
    /// take deltas around a frame.
    pub(crate) fn rows_built_counter(&self) -> Rc<Cell<u64>> {
        Rc::clone(&self.rows_built)
    }

    /// The tree index to reveal, returned once per reveal target and
    /// generation.
    ///
    /// A later repaint with the same target and generation does not move the
    /// list; the same target with a fresh generation (for example the reveal
    /// command after a manual scroll) does.
    pub(crate) fn take_tree_reveal(
        &self,
        reveal: Option<&Reveal>,
        generation: u64,
    ) -> Option<usize> {
        let next = reveal.map(|reveal| (reveal.clone(), generation));
        let previous = self.revealed_tree.replace(next.clone());
        if previous == next {
            return None;
        }
        next.and_then(|(reveal, _)| self.rows.index_of(&reveal))
    }

    /// The history index to reveal, returned once per selected entry.
    ///
    /// A selection the current filter hides is not consumed: the stored value
    /// stays put, so clearing the filter can still reveal it later.
    pub(crate) fn take_history_reveal(&self, selected: Option<HistoryId>) -> Option<usize> {
        let id = selected?;
        let index = *self.history_positions.get(&id)?;
        if self.revealed_history.get() == Some(id) {
            return None;
        }
        self.revealed_history.set(Some(id));
        Some(index)
    }

    /// Tree walks performed so far. Test-only.
    #[cfg(test)]
    pub(crate) fn walks(&self) -> u64 {
        self.walks
    }

    /// Index builds performed so far. Test-only.
    #[cfg(test)]
    pub(crate) fn index_builds(&self) -> u64 {
        self.index_builds
    }

    /// Search-cache builds performed so far. Test-only.
    #[cfg(test)]
    pub(crate) fn search_builds(&self) -> u64 {
        self.search.builds
    }

    /// Rows both lists have constructed so far. Test-only.
    #[cfg(test)]
    pub(crate) fn rows_built(&self) -> u64 {
        self.rows_built.get()
    }

    /// The tree list's current vertical scroll offset. Test-only.
    #[cfg(test)]
    pub(crate) fn tree_offset(&self) -> Pixels {
        self.tree_scroll.0.borrow().base_handle.offset().y
    }

    /// The history list's current vertical scroll offset. Test-only.
    #[cfg(test)]
    pub(crate) fn history_offset(&self) -> Pixels {
        self.history_list.scroll_px_offset_for_scrollbar().y
    }

    /// The history list's largest vertical scroll offset. Test-only.
    #[cfg(test)]
    pub(crate) fn history_max_offset(&self) -> Pixels {
        self.history_list.max_offset_for_scrollbar().height
    }

    /// Clears the row-build counter. Test-only, so a repaint can be measured.
    #[cfg(test)]
    pub(crate) fn reset_rows_built(&self) {
        self.rows_built.set(0);
    }

    /// Rebuilds the rows when the key no longer matches.
    ///
    /// A closed section stores only its count: neither the collections tree
    /// nor the history list is walked while it cannot be painted. A closed
    /// collections section only happens with an empty filter, where the count
    /// is the loaded collections themselves.
    ///
    /// The key comparison reads the cached lowercase filter and compares
    /// integers for the generation and the expansion epoch, so an unchanged
    /// repaint neither allocates nor walks the expansion sets.
    pub(crate) fn refresh(
        &mut self,
        app: &AppState,
        show_collections: bool,
        show_history: bool,
        expansion_epoch: u64,
    ) {
        let filter = app.sidebar_filter_lower();
        let reveal = app.sidebar_reveal();
        let reveal_generation = app.reveal_generation();
        let generation = app.workspace().navigation_generation();
        let active_environment = app.active_environment();
        let unchanged = self.key.as_ref().is_some_and(|key| {
            key.generation == generation
                && key.active_environment.as_deref() == active_environment
                && key.filter.as_str() == filter
                && key.expansion_epoch == expansion_epoch
                && key.reveal.as_ref() == reveal.as_ref()
                && key.reveal_generation == reveal_generation
                && key.show_collections == show_collections
                && key.show_history == show_history
        });
        if unchanged {
            return;
        }

        self.collections.clear();
        if show_collections {
            #[cfg(test)]
            {
                self.walks += 1;
            }
            self.search.ensure(generation, &app.workspace().collections);
            self.collections = self.search.visible_collections(
                &app.workspace().collections,
                filter,
                |slug| app.collection_expanded(slug),
                |id| app.folder_expanded(id),
                reveal.as_ref(),
            );
            self.collection_count = self.collections.len();
        } else {
            self.collection_count = app.workspace().collections.len();
        }

        // The flat index follows the same visible rows the tree built, in the
        // same order: a collection, then its folders and requests, with the
        // empty child rows in the positions they paint.
        let mut rows = SidebarRows::default();
        if show_collections {
            let show_empty_folders = filter.is_empty();
            for collection in &self.collections {
                rows.push_collection(collection, show_empty_folders);
            }
        }
        self.rows = Rc::new(rows);

        let mut history = Vec::new();
        let mut history_positions = HashMap::new();
        if show_history {
            // The linked request is resolved once per entry, not once per
            // rendered row: the resolution compares a whole spec, and the
            // name it yields is what the row shows and what the search reads.
            for (index, entry) in app.history().entries.iter().enumerate() {
                let linked_name = app.linked_history_name(entry);
                let matches = filter.is_empty()
                    || entry.request.url.to_lowercase().contains(filter)
                    || entry
                        .request
                        .method
                        .as_str()
                        .to_lowercase()
                        .contains(filter)
                    || linked_name
                        .as_deref()
                        .is_some_and(|name| name.to_lowercase().contains(filter));
                if matches {
                    history_positions.insert(entry.id, history.len());
                    history.push(NavHistoryRow {
                        index,
                        id: entry.id,
                        linked_name,
                    });
                }
            }
            self.history_count = history.len();
        } else {
            self.history_count = app.history().entries.len();
        }

        // The list's measured rows must follow the count, or a deleted entry
        // leaves a phantom row and a new one is never measured. The old and new
        // id sequences share a prefix and a suffix around whatever changed, so
        // an append, a prepend, a filter hiding a middle entry, or a middle
        // deletion splices only the difference. Unchanged rows keep their
        // measurements.
        //
        // A closed section empties the list, and reopening it splices in rows
        // with no measured height. That transition resets the list instead, so
        // the next paint measures every row and the scrollbar and an offscreen
        // reveal stay exact.
        let old_history = self.history.as_slice();
        let old_len = old_history.len();
        let previous = self.history_list.item_count();
        let next = history.len();
        if previous != old_len {
            // The list diverged from the rows (an earlier transition reset one
            // but not the other); rebuild the count rather than splice.
            self.history_list.reset(next);
        } else if next == 0 {
            self.history_list.reset(0);
        } else if previous == 0 {
            self.history_list.reset(next);
        } else {
            let prefix = old_history
                .iter()
                .zip(&history)
                .take_while(|(old, new)| old.id == new.id)
                .count();
            let shared = old_len.min(next) - prefix;
            let suffix = old_history
                .iter()
                .rev()
                .zip(history.iter().rev())
                .take(shared)
                .take_while(|(old, new)| old.id == new.id)
                .count();
            let removed = old_len - prefix - suffix;
            let added = next - prefix - suffix;
            if removed != 0 || added != 0 {
                self.history_list.splice(prefix..old_len - suffix, added);
            }
        }
        self.history = Rc::new(history);
        self.history_positions = history_positions;

        #[cfg(test)]
        {
            self.index_builds += 1;
        }
        self.key = Some(NavigationKey {
            generation,
            active_environment: active_environment.map(str::to_owned),
            filter: filter.to_owned(),
            expansion_epoch,
            reveal,
            reveal_generation,
            show_collections,
            show_history,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::tree;
    use posthaste_core::model::{Collection, Folder, HttpMethod, RequestSpec};
    use posthaste_core::storage::RequestEntry;

    fn request(
        name: &str,
        url: &str,
        method: HttpMethod,
        folder_id: Option<FolderId>,
    ) -> RequestEntry {
        let mut spec = RequestSpec::new(name);
        spec.url = url.to_owned();
        spec.method = method;
        spec.folder_id = folder_id;
        RequestEntry::Loaded(Box::new(spec))
    }

    fn loaded(
        slug: &str,
        name: &str,
        folders: Vec<Folder>,
        requests: Vec<RequestEntry>,
    ) -> LoadedCollection {
        let mut collection = Collection::new(slug, name);
        collection.folders = folders;
        LoadedCollection {
            collection,
            requests,
        }
    }

    struct Sample {
        collections: Vec<LoadedCollection>,
        auth: FolderId,
        tokens: FolderId,
        billing: FolderId,
        cafe: FolderId,
        refresh: RequestId,
        token: RequestId,
        pay: RequestId,
        status: RequestId,
    }

    /// API/
    ///   Auth/
    ///     Login
    ///     Tokens/
    ///       Refresh
    ///   Billing/
    ///     Pay
    ///   Café/
    ///     Tokén
    ///   Status
    /// Other/
    ///   Alpha
    /// Money (slug billing-service)/
    ///   Invoice
    fn sample() -> Sample {
        let auth = Folder::new("Auth", None);
        let tokens = Folder::new("Tokens", Some(auth.id));
        let billing = Folder::new("Billing", None);
        let cafe = Folder::new("Café", None);
        let login = request(
            "Login",
            "https://api.test/login",
            HttpMethod::Post,
            Some(auth.id),
        );
        let refresh = request(
            "Refresh",
            "https://api.test/refresh",
            HttpMethod::Get,
            Some(tokens.id),
        );
        let pay = request(
            "Pay",
            "https://api.test/pay",
            HttpMethod::Put,
            Some(billing.id),
        );
        let status = request("Status", "https://api.test/status", HttpMethod::Patch, None);
        let token = request(
            "Tokén",
            "https://api.test/token",
            HttpMethod::Get,
            Some(cafe.id),
        );
        let api = loaded(
            "api",
            "API",
            vec![auth.clone(), tokens.clone(), billing.clone(), cafe.clone()],
            vec![
                login,
                refresh.clone(),
                pay.clone(),
                status.clone(),
                token.clone(),
            ],
        );
        let other = loaded(
            "other",
            "Other",
            Vec::new(),
            vec![request(
                "Alpha",
                "https://other.test/alpha",
                HttpMethod::Get,
                None,
            )],
        );
        let money = loaded(
            "billing-service",
            "Money",
            Vec::new(),
            vec![request(
                "Invoice",
                "https://money.test/invoice",
                HttpMethod::Get,
                None,
            )],
        );
        Sample {
            collections: vec![api, other, money],
            auth: auth.id,
            tokens: tokens.id,
            billing: billing.id,
            cafe: cafe.id,
            refresh: refresh.id(),
            token: token.id(),
            pay: pay.id(),
            status: status.id(),
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct RowView {
        kind: &'static str,
        name: String,
        id: String,
        depth: usize,
        expanded: bool,
        has_children: bool,
        request_count: Option<usize>,
        method: Option<HttpMethod>,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct CollectionView {
        name: String,
        expanded: bool,
        request_count: usize,
        rows: Vec<RowView>,
    }

    fn nav_view(collections: &[NavCollection]) -> Vec<CollectionView> {
        collections
            .iter()
            .map(|collection| CollectionView {
                name: collection.name.clone(),
                expanded: collection.expanded,
                request_count: collection.request_count,
                rows: collection
                    .rows
                    .iter()
                    .map(|row| match row {
                        NavRow::Folder(folder) => RowView {
                            kind: "folder",
                            name: folder.name.clone(),
                            id: folder.id.to_string(),
                            depth: folder.depth,
                            expanded: folder.expanded,
                            has_children: folder.has_children,
                            request_count: folder.request_count,
                            method: None,
                        },
                        NavRow::Request(request) => RowView {
                            kind: "request",
                            name: request.name.clone(),
                            id: request.id.to_string(),
                            depth: request.depth,
                            expanded: false,
                            has_children: false,
                            request_count: None,
                            method: Some(request.method),
                        },
                    })
                    .collect(),
            })
            .collect()
    }

    fn tree_view(collections: &[tree::VisibleCollection<'_>]) -> Vec<CollectionView> {
        collections
            .iter()
            .map(|visible| CollectionView {
                name: visible.entry.collection.name.clone(),
                expanded: visible.expanded,
                request_count: visible.entry.requests.len(),
                // A collapsed collection stores no rows in the navigation
                // model, so compare only the rows a paint would show.
                rows: if visible.expanded {
                    visible
                        .rows
                        .iter()
                        .map(|row| match row.row {
                            tree::RowRef::Folder(folder) => RowView {
                                kind: "folder",
                                name: folder.name.clone(),
                                id: folder.id.to_string(),
                                depth: row.depth,
                                expanded: row.expanded,
                                has_children: row.has_children,
                                request_count: row.request_count,
                                method: None,
                            },
                            tree::RowRef::Request(request) => RowView {
                                kind: "request",
                                name: request.name().to_owned(),
                                id: request.id().to_string(),
                                depth: row.depth,
                                expanded: row.expanded,
                                has_children: row.has_children,
                                request_count: row.request_count,
                                method: Some(request.method()),
                            },
                        })
                        .collect()
                } else {
                    Vec::new()
                },
            })
            .collect()
    }

    /// The sidebar applies the filter after trimming and lowercasing it.
    fn normalized(raw: &str) -> String {
        raw.trim().to_lowercase()
    }

    fn assert_matches_scan(
        search: &NavigationSearch,
        collections: &[LoadedCollection],
        raw_filter: &str,
        expanded_collections: &HashSet<String>,
        expanded_folders: &HashSet<FolderId>,
        reveal: Option<&Reveal>,
    ) {
        let filter = normalized(raw_filter);
        let nav = search.visible_collections(
            collections,
            &filter,
            |slug| expanded_collections.contains(slug),
            |id| expanded_folders.contains(&id),
            reveal,
        );
        let scan = tree::visible_collections(
            collections,
            &filter,
            |slug| expanded_collections.contains(slug),
            |id| expanded_folders.contains(&id),
            reveal,
        );
        assert_eq!(
            nav_view(&nav),
            tree_view(&scan),
            "filter {filter:?}, reveal {reveal:?}"
        );
    }

    #[test]
    fn cached_search_matches_the_scan_for_filters_expansion_and_reveals() {
        let sample = sample();
        let mut search = NavigationSearch::default();
        search.ensure(1, &sample.collections);

        let mut expanded_collections = HashSet::new();
        let mut expanded_folders = HashSet::new();
        let filters = [
            "",
            "   ",
            "auth",
            "  AUTH  ",
            "café",
            "TOKÉN",
            "páy",
            "patch",
            "billing-service",
            "money",
            "nomatch-xyz",
        ];
        for raw in filters {
            assert_matches_scan(
                &search,
                &sample.collections,
                raw,
                &expanded_collections,
                &expanded_folders,
                None,
            );
        }

        // A collapsed collection paints no rows; an open one follows its
        // stored folder disclosure.
        expanded_collections.insert("api".to_owned());
        for raw in ["", "auth", "nomatch-xyz"] {
            assert_matches_scan(
                &search,
                &sample.collections,
                raw,
                &expanded_collections,
                &expanded_folders,
                None,
            );
        }

        expanded_folders.insert(sample.auth);
        expanded_folders.insert(sample.billing);
        for raw in ["", "tokens", "status", "café", "invoice"] {
            assert_matches_scan(
                &search,
                &sample.collections,
                raw,
                &expanded_collections,
                &expanded_folders,
                None,
            );
        }

        for id in [sample.auth, sample.tokens, sample.billing, sample.cafe] {
            expanded_folders.insert(id);
        }
        for raw in ["", "refresh", "tokén", "money", "billing-service"] {
            assert_matches_scan(
                &search,
                &sample.collections,
                raw,
                &expanded_collections,
                &expanded_folders,
                None,
            );
        }

        // A reveal keeps a non-matching item and its ancestor chain visible.
        let reveals = [
            Reveal::folder("api", sample.billing),
            Reveal::folder("api", sample.cafe),
            Reveal::request("api", sample.refresh),
            Reveal::request("api", sample.token),
            Reveal::collection("api"),
            Reveal::collection("other"),
            Reveal::folder("other", sample.auth),
        ];
        for reveal in &reveals {
            for raw in ["", "nomatch-xyz", "auth"] {
                assert_matches_scan(
                    &search,
                    &sample.collections,
                    raw,
                    &expanded_collections,
                    &expanded_folders,
                    Some(reveal),
                );
            }
        }
    }

    fn rename_request(collections: &mut [LoadedCollection], id: RequestId, name: &str) {
        let request = collections[0]
            .requests
            .iter_mut()
            .find(|request| request.id() == id)
            .expect("request");
        request.spec_mut().expect("loaded request").name = name.to_owned();
    }

    fn move_request(collections: &mut [LoadedCollection], id: RequestId, folder: Option<FolderId>) {
        let request = collections[0]
            .requests
            .iter_mut()
            .find(|request| request.id() == id)
            .expect("request");
        request.spec_mut().expect("loaded request").folder_id = folder;
    }

    #[test]
    fn cached_search_matches_the_scan_after_create_rename_move_and_delete() {
        let mut sample = sample();
        let mut search = NavigationSearch::default();
        let mut generation = 10;
        search.ensure(generation, &sample.collections);
        assert_eq!(search.builds, 1);

        let mut expanded_collections = HashSet::new();
        expanded_collections.insert("api".to_owned());
        let mut expanded_folders = HashSet::new();
        expanded_folders.insert(sample.auth);
        let filters = ["", "added", "zulu login", "refresh", "pay", "tokén"];

        for raw in filters {
            assert_matches_scan(
                &search,
                &sample.collections,
                raw,
                &expanded_collections,
                &expanded_folders,
                None,
            );
        }

        // Create: a new request at the collection root.
        sample.collections[0].requests.push(request(
            "Added",
            "https://api.test/added",
            HttpMethod::Get,
            None,
        ));
        generation += 1;
        search.ensure(generation, &sample.collections);
        assert_eq!(search.builds, 2);
        for raw in filters {
            assert_matches_scan(
                &search,
                &sample.collections,
                raw,
                &expanded_collections,
                &expanded_folders,
                None,
            );
        }

        // Rename: the sibling order follows the new lowercase name.
        rename_request(&mut sample.collections, sample.status, "Zulu Status");
        generation += 1;
        search.ensure(generation, &sample.collections);
        for raw in filters {
            assert_matches_scan(
                &search,
                &sample.collections,
                raw,
                &expanded_collections,
                &expanded_folders,
                None,
            );
        }

        // Move: one request into a folder, another back to the collection root.
        move_request(&mut sample.collections, sample.pay, Some(sample.auth));
        move_request(&mut sample.collections, sample.refresh, None);
        generation += 1;
        search.ensure(generation, &sample.collections);
        for raw in filters {
            assert_matches_scan(
                &search,
                &sample.collections,
                raw,
                &expanded_collections,
                &expanded_folders,
                Some(&Reveal::request("api", sample.pay)),
            );
        }

        // Delete: the removed request no longer appears in any filter.
        sample.collections[0]
            .requests
            .retain(|request| request.id() != sample.token);
        generation += 1;
        search.ensure(generation, &sample.collections);
        assert_eq!(search.builds, 5);
        for raw in filters {
            assert_matches_scan(
                &search,
                &sample.collections,
                raw,
                &expanded_collections,
                &expanded_folders,
                Some(&Reveal::folder("api", sample.tokens)),
            );
        }
    }

    #[test]
    fn typing_a_filter_reuses_the_sorted_search_structure() {
        let sample = sample();
        let mut search = NavigationSearch::default();
        search.ensure(42, &sample.collections);
        assert_eq!(search.builds, 1);

        let expanded_collections: HashSet<String> = ["api".to_owned()].into();
        let expanded_folders: HashSet<FolderId> = [sample.auth].into();
        for raw in ["", "auth", "café", "tokén", "AUTH"] {
            let filter = normalized(raw);
            let _ = search.visible_collections(
                &sample.collections,
                &filter,
                |slug| expanded_collections.contains(slug),
                |id| expanded_folders.contains(&id),
                None,
            );
        }
        assert_eq!(
            search.builds, 1,
            "a filter keystroke reuses the pre-lowercased keys and sorted tree"
        );

        // A workspace mutation rebuilds the structure exactly once.
        search.ensure(43, &sample.collections);
        assert_eq!(search.builds, 2);
        search.ensure(43, &sample.collections);
        assert_eq!(search.builds, 2, "an unchanged generation is reused");
    }
}
