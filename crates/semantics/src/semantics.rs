pub mod annotations;
pub mod check;
pub mod dense;
pub mod diagnostics;
mod exhaustiveness;
pub mod hir;
pub mod infer;
mod intern;
pub mod lints;
pub mod load_index;
pub mod metadata;
pub mod naming;
pub mod native;
pub mod s4;
pub mod session;
mod sorted;
pub mod stubs;
pub mod testing;
pub mod top_level;
pub mod types;

use {
    crate::{
        check::CheckedType,
        hir::{ExpressionKind, Symbol},
        infer::InferenceTable,
        naming::RefClassKey,
        sorted::{SortedMap, SortedSet},
        types::{NativeScalar, Ty, TyKind},
    },
    rustc_hash::{FxHashMap, FxHashSet},
    salsa::plumbing::AsId,
    smallvec::SmallVec,
    std::{
        cell::{Cell, RefCell},
        collections::{BTreeMap, BTreeSet},
        num::NonZero,
        sync::{
            Arc, Condvar, Mutex, MutexGuard,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        },
    },
    syntax::{
        NodeOrToken, NodeRef, Parse, SyntaxKind, SyntaxNode, TextRange, TextSize, Tree,
        annotation::{AnnotationTarget, attached_annotation, formals, statement_annotations},
        ast::{BinaryExpr, is_expression_kind, name_text},
        matching_nodes, paired_comment_definition,
    },
    thin_vec::ThinVec,
};

/// Analysis walks recurse as deeply as the source nests, so commands and analysis workers
/// run on threads with this stack rather than `ulimit -s`'s.
pub const ANALYSIS_STACK_SIZE: usize = 64 * 1024 * 1024;

#[salsa::db]
pub trait Db: salsa::Database {
    /// The one home of the host's syntax trees ([`parse`]).
    fn trees(&self) -> &TreeStore;

    /// Whether an item's check keeps the per-expression facts that only editor features and
    /// rewrites read (expression and pattern types, chosen overloads, callee targets). A host
    /// that only reports diagnostics leaves them out, because resolving every recorded type is a
    /// large share of a check's cost.
    fn editor_facts(&self) -> bool {
        true
    }
}

#[salsa::db]
#[derive(Clone, Default)]
pub struct RootDatabase {
    storage: salsa::Storage<Self>,
    /// Shared across storage-handle clones, so every handle reads and fills the same trees.
    trees: Arc<TreeStore>,
    without_editor_facts: bool,
}

impl RootDatabase {
    /// For a command that analyses a project once and exits, such as `ry check`. It reads each
    /// file's tree in one pass, which holds the tree, and afterwards mostly what was derived
    /// from it, so it keeps a few trees per core rather than one per file. `editor_facts` is
    /// [`Db::editor_facts`].
    pub fn for_command(editor_facts: bool) -> RootDatabase {
        RootDatabase {
            storage: salsa::Storage::default(),
            trees: Arc::new(TreeStore::bounded(
                std::thread::available_parallelism().map_or(1, NonZero::get) * 4,
            )),
            without_editor_facts: !editor_facts,
        }
    }
}

#[salsa::db]
impl salsa::Database for RootDatabase {}

#[salsa::db]
impl Db for RootDatabase {
    fn trees(&self) -> &TreeStore {
        &self.trees
    }

    fn editor_facts(&self) -> bool {
        !self.without_editor_facts
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, salsa::SalsaValue)]
pub enum DocumentKind {
    /// A file of the package namespace (`R/`).
    Package,
    /// A testthat test file (`tests/testthat/test-*.R`). testthat runs each one in its own
    /// environment, so it reads its own bindings, the helpers and the package namespace, and
    /// contributes to none of them.
    Test,
    /// A testthat helper or setup file (`helper-*.R`, `setup-*.R`), which testthat sources
    /// into the environment every test file runs in.
    TestHelper,
    /// A standalone script, which reads the package namespace and its own bindings only.
    Script,
}

/// The kind of a file directly in `tests/testthat/`, from its name alone.
pub fn test_document_kind(file_name: &str) -> DocumentKind {
    if file_name.starts_with("helper") || file_name.starts_with("setup") {
        DocumentKind::TestHelper
    } else {
        DocumentKind::Test
    }
}

#[salsa::input(debug)]
pub struct SourceFile {
    #[returns(deref)]
    pub text: String,
    pub kind: DocumentKind,
    /// The file's index in a console session, whose earlier commands it reads (see
    /// [`session`]).
    #[default]
    pub command: Option<u32>,
    /// The file each literal `source()` call reads, in call order, as a host that runs the code
    /// resolved it on reading the file; `None` resolves the calls through [`SourcePaths`]. Set
    /// once, before anything reads it, so the files a console command sourced stay the ones it
    /// ran, however the files on disk change later.
    #[default]
    #[returns(ref)]
    pub sources: Option<Box<[SourceFile]>>,
}

/// The file's syntax tree, from the host's [`TreeStore`]. No query memoizes a tree: a query that
/// reads one records the read of the file's text, and keeps only what it derives.
pub fn parse(db: &dyn Db, file: SourceFile) -> Parse {
    parse_stamped(db, file).0
}

/// The file's tree with the stamp of each child node of its root, in source order.
fn parse_stamped(db: &dyn Db, file: SourceFile) -> (Parse, Arc<[SyntaxStamp]>) {
    db.trees()
        .parse(file, file.text(db), salsa::plumbing::current_revision(db))
}

/// Names the syntax of one top-level node. A node keeps its stamp across the edits that leave
/// its subtree equal, wherever it moves in its file, and no two different subtrees ever share
/// one. So a query that depends on an item's stamp alone ([`item_stamp`]) is valid for as long
/// as the item's syntax is, and an edit lowers only the items it changed.
pub type SyntaxStamp = u64;

/// The stamp of an item that has no node.
const NO_STAMP: SyntaxStamp = 0;

/// The syntax trees a host holds, one per file at most. Trees live here rather than in query
/// memos for two reasons. An edit reparses by splicing the file's previous tree, which a memo
/// has already dropped by the time the query runs again. And how long a tree stays is the
/// host's choice, not the analysis's: an editor session keeps every tree, because position
/// requests read them at any time, while a command that checks once keeps the tree of each file
/// a worker holds ([`TreeStore::hold`]) and a few more, which bounds its memory by its thread
/// count instead of the project.
///
/// A dropped tree is parsed again on the next read, so capacity changes time and memory only:
/// a spliced or repeated parse is byte- and error-identical to a fresh one.
///
/// Files are spread over shards with a lock each, so workers reading different files rarely
/// meet, and a parse runs outside every lock. A worker that asks for a file another worker is
/// parsing waits for that tree instead of parsing a second one.
pub struct TreeStore {
    shards: [Shard; SHARD_COUNT],
    capacity: usize,
    stored: AtomicUsize,
    /// Counts reads, so the tree with the smallest reading is the least recently read.
    clock: AtomicU64,
    parses: AtomicU64,
    next_stamp: AtomicU64,
}

const SHARD_COUNT: usize = 16;

#[derive(Default)]
struct Shard {
    trees: Mutex<ShardTrees>,
    /// Signalled when a parse of one of the shard's files ends.
    parsed: Condvar,
}

#[derive(Default)]
struct ShardTrees {
    entries: FxHashMap<SourceFile, StoredTree>,
    /// How many [`TreeHold`]s are open on a file. A held file's tree is never dropped.
    holds: FxHashMap<SourceFile, u32>,
    /// The files a worker is parsing.
    parsing: SmallVec<[SourceFile; 2]>,
}

struct StoredTree {
    parse: Parse,
    stamps: Stamps,
    /// The revision at which the tree was last compared with the file's text. A text cannot
    /// change within a revision, so a read at the same revision skips the comparison.
    confirmed: salsa::Revision,
    last_read: u64,
}

/// The stamps of one tree's top-level nodes.
#[derive(Clone)]
struct Stamps {
    /// One stamp per child node of the root, in file order.
    in_order: Arc<[SyntaxStamp]>,
    /// Each stamp beside its node's position among the tree's elements, sorted by stamp. An
    /// edit leaves the stamps of a file out of order, and every item of a file asks for its
    /// node by stamp, so without this each of them would walk the root's children.
    positions: Arc<[(SyntaxStamp, u32)]>,
}

/// Keeps one file's tree in a bounded store until dropped. A worker that derives everything it
/// needs from a file in one pass holds the file for that pass, so the pass parses once however
/// many trees other workers read meanwhile.
pub struct TreeHold<'a> {
    store: &'a TreeStore,
    file: SourceFile,
}

impl Drop for TreeHold<'_> {
    fn drop(&mut self) {
        let mut trees = self.store.shard(self.file).lock();
        if let Some(count) = trees.holds.get_mut(&self.file) {
            *count -= 1;
            if *count == 0 {
                trees.holds.remove(&self.file);
            }
        }
    }
}

/// Marks a file as being parsed until dropped, which a panic in the parser does too, so a
/// worker waiting for the tree parses it itself instead of waiting forever.
struct Parsing<'a> {
    shard: &'a Shard,
    file: SourceFile,
}

impl Drop for Parsing<'_> {
    fn drop(&mut self) {
        self.shard.lock().parsing.retain(|file| *file != self.file);
        self.shard.parsed.notify_all();
    }
}

impl Shard {
    fn lock(&self) -> MutexGuard<'_, ShardTrees> {
        // A worker panics under this lock only between two complete changes, so the trees of a
        // poisoned shard are coherent.
        self.trees
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Default for TreeStore {
    /// A store that keeps every tree.
    fn default() -> TreeStore {
        TreeStore::bounded(usize::MAX)
    }
}

impl TreeStore {
    /// A store for a host that reads each file's tree in one pass per worker. It keeps every
    /// held tree and, up to `capacity` in total, the most recently read others, which serve
    /// the reads a pass makes of a file it does not hold without a parse for each.
    pub fn bounded(capacity: usize) -> TreeStore {
        TreeStore {
            shards: Default::default(),
            capacity,
            stored: AtomicUsize::new(0),
            clock: AtomicU64::new(0),
            parses: AtomicU64::new(0),
            next_stamp: AtomicU64::new(NO_STAMP + 1),
        }
    }

    /// Keeps `file`'s tree until the hold is dropped.
    pub fn hold(&self, file: SourceFile) -> TreeHold<'_> {
        *self.shard(file).lock().holds.entry(file).or_default() += 1;
        TreeHold { store: self, file }
    }

    /// How many trees the store holds.
    pub fn stored(&self) -> usize {
        self.stored.load(Ordering::Relaxed)
    }

    /// How many texts the store has parsed, which pins that an edit parses one file.
    pub fn parses(&self) -> u64 {
        self.parses.load(Ordering::Relaxed)
    }

    fn shard(&self, file: SourceFile) -> &Shard {
        &self.shards[file.as_id().index() as usize % SHARD_COUNT]
    }

    fn parse(
        &self,
        file: SourceFile,
        text: &str,
        revision: salsa::Revision,
    ) -> (Parse, Arc<[SyntaxStamp]>) {
        let shard = self.shard(file);
        let mut trees = shard.lock();
        let previous = loop {
            if let Some(stored) = trees.entries.get_mut(&file)
                && (stored.confirmed == revision || stored.parse.text() == text)
            {
                stored.confirmed = revision;
                stored.last_read = self.clock.fetch_add(1, Ordering::Relaxed);
                return (stored.parse.clone(), stored.stamps.in_order.clone());
            }
            if !trees.parsing.contains(&file) {
                break trees
                    .entries
                    .get(&file)
                    .map(|stored| (stored.parse.clone(), stored.stamps.clone()));
            }
            trees = shard
                .parsed
                .wait(trees)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        };
        trees.parsing.push(file);
        drop(trees);
        let parsing = Parsing { shard, file };
        let parse = match &previous {
            Some((old, _)) => {
                let (deleted, inserted) = derived_edit(old.text(), text);
                syntax::reparse(old, text, deleted, inserted)
            }
            None => syntax::parse(text),
        };
        let stamps = self.stamps(previous.as_ref(), &parse);
        let in_order = stamps.in_order.clone();
        self.parses.fetch_add(1, Ordering::Relaxed);
        let stored = StoredTree {
            parse: parse.clone(),
            stamps,
            confirmed: revision,
            last_read: self.clock.fetch_add(1, Ordering::Relaxed),
        };
        if shard.lock().entries.insert(file, stored).is_none() {
            self.stored.fetch_add(1, Ordering::Relaxed);
        }
        drop(parsing);
        while self.stored.load(Ordering::Relaxed) > self.capacity {
            if !self.drop_least_recently_read(file) {
                break;
            }
        }
        (parse, in_order)
    }

    /// One stamp per child node of `parse`'s root. A node at the start or the end of the file
    /// whose subtree equals its counterpart's in `previous` keeps that stamp, which covers
    /// every node outside the one region an edit changes. Every other node gets a stamp no
    /// node has had.
    fn stamps(&self, previous: Option<&(Parse, Stamps)>, parse: &Parse) -> Stamps {
        let tree = parse.tree();
        let nodes: SmallVec<[NodeRef<'_>; 64]> = tree.root().child_nodes().collect();
        let mut stamps = vec![NO_STAMP; nodes.len()];
        if let Some((old, old_stamps)) = previous {
            let old_stamps = &old_stamps.in_order;
            let old_tree = old.tree();
            let old_nodes: SmallVec<[NodeRef<'_>; 64]> = old_tree.root().child_nodes().collect();
            let same = |(old_node, node): &(&NodeRef<'_>, &NodeRef<'_>)| {
                old_tree.subtree(**old_node) == tree.subtree(**node)
            };
            let prefix = old_nodes.iter().zip(&nodes).take_while(same).count();
            let suffix = old_nodes[prefix..]
                .iter()
                .rev()
                .zip(nodes[prefix..].iter().rev())
                .take_while(same)
                .count();
            stamps[..prefix].copy_from_slice(&old_stamps[..prefix]);
            stamps[nodes.len() - suffix..].copy_from_slice(&old_stamps[old_nodes.len() - suffix..]);
        }
        let fresh = stamps.iter().filter(|&&stamp| stamp == NO_STAMP).count() as u64;
        let first = self.next_stamp.fetch_add(fresh, Ordering::Relaxed);
        for (stamp, fresh) in stamps
            .iter_mut()
            .filter(|stamp| **stamp == NO_STAMP)
            .zip(first..)
        {
            *stamp = fresh;
        }
        let mut positions: Vec<(SyntaxStamp, u32)> = stamps
            .iter()
            .zip(&nodes)
            .map(|(&stamp, node)| (stamp, node.position()))
            .collect();
        positions.sort_unstable();
        Stamps {
            in_order: stamps.into(),
            positions: positions.into(),
        }
    }

    /// The subtree of the top-level node of `file` that carries `stamp`, when the store holds
    /// the tree the stamp was read from. A bounded store may have dropped that tree, and a
    /// tree parsed in its place has stamps of its own.
    fn stamped(&self, file: SourceFile, stamp: SyntaxStamp) -> Option<Tree> {
        let (parse, positions) = {
            let mut trees = self.shard(file).lock();
            let stored = trees.entries.get_mut(&file)?;
            stored.last_read = self.clock.fetch_add(1, Ordering::Relaxed);
            (stored.parse.clone(), stored.stamps.positions.clone())
        };
        let found = positions
            .binary_search_by_key(&stamp, |&(held, _)| held)
            .ok()?;
        let tree = parse.tree();
        Some(tree.subtree(tree.node_at(positions[found].1)?))
    }

    /// Drops the tree read longest ago that no worker holds, never `keep`'s. Whether there was
    /// one to consider.
    fn drop_least_recently_read(&self, keep: SourceFile) -> bool {
        let mut oldest: Option<(u64, SourceFile)> = None;
        for shard in &self.shards {
            let trees = shard.lock();
            for (&file, stored) in &trees.entries {
                if file != keep
                    && !trees.holds.contains_key(&file)
                    && oldest.is_none_or(|(read, _)| stored.last_read < read)
                {
                    oldest = Some((stored.last_read, file));
                }
            }
        }
        let Some((_, file)) = oldest else {
            return false;
        };
        let mut trees = self.shard(file).lock();
        // Another worker may have taken a hold since the scan, and then the next scan passes
        // the file over.
        if !trees.holds.contains_key(&file) && trees.entries.remove(&file).is_some() {
            self.stored.fetch_sub(1, Ordering::Relaxed);
        }
        true
    }
}

/// The one edit turning `old` into `new` (replaced range in `old`, replacement
/// length); several accumulated edits collapse into one region.
fn derived_edit(old: &str, new: &str) -> (TextRange, TextSize) {
    let mut prefix = old
        .as_bytes()
        .iter()
        .zip(new.as_bytes())
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(prefix) {
        prefix -= 1;
    }
    let limit = old.len().min(new.len()) - prefix;
    let mut suffix = old
        .as_bytes()
        .iter()
        .rev()
        .zip(new.as_bytes().iter().rev())
        .take_while(|(a, b)| a == b)
        .count()
        .min(limit);
    while !old.is_char_boundary(old.len() - suffix) {
        suffix -= 1;
    }
    (
        TextRange::new(
            TextSize::from(prefix as u32),
            TextSize::from((old.len() - suffix) as u32),
        ),
        TextSize::from((new.len() - suffix - prefix) as u32),
    )
}

/// Identity is insertion-stable (kind, name, parent, disambiguator), never a
/// position: inserting an unrelated item must not invalidate later items' memos.
#[salsa::interned(debug)]
pub struct Item<'db> {
    pub file: SourceFile,
    pub kind: ItemKind,
    #[returns(copy)]
    pub name: Option<Symbol>,
    pub parent: Option<Item<'db>>,
    pub disambiguator: u32,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, salsa::SalsaValue, serde::Serialize, serde::Deserialize,
)]
pub enum ItemKind {
    Function,
    Value,
    Statement,
}

/// Structure and identity only, with no spans or bodies, so an edit inside one body
/// leaves it equal and cuts off. Borrowed: per-item work reads it once per item.
#[salsa::tracked(returns(ref))]
pub fn item_tree<'db>(db: &'db dyn Db, file: SourceFile) -> Vec<Item<'db>> {
    item_spans(db, file).iter().map(|span| span.item).collect()
}

/// The item's subtree with offsets counted from its start, so what is derived from it is the
/// same wherever the item sits in its file. Item innards must be read through this (never
/// `parse`), and spans derived from it stay item-relative until the rendering edge.
///
/// The only dependency it records is the item's [`item_stamp`]. A query that reads an item
/// through this therefore runs again when that item's syntax changes, and not when another
/// item of the file does. A bounded store may have dropped the tree the stamp names, and then
/// the read parses the file again and depends on its text like any other read of the tree.
pub fn item_syntax<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<ItemSyntax> {
    let stamp = item_stamp(db, item);
    if stamp == NO_STAMP {
        return None;
    }
    let tree = match db.trees().stamped(*item.file(db), stamp) {
        Some(tree) => tree,
        None => item_node(db, item)?.subtree(),
    };
    Some(ItemSyntax(Arc::new(tree)))
}

/// The stamp of the item's syntax, [`NO_STAMP`] for an item without a node. It runs again for
/// every item of an edited file, and for every item the edit left alone it comes out equal,
/// so nothing derived from those items' syntax runs again.
#[salsa::tracked(returns(copy))]
fn item_stamp<'db>(db: &'db dyn Db, item: Item<'db>) -> SyntaxStamp {
    let Some(span) = item_span(db, item) else {
        return NO_STAMP;
    };
    let file = *item.file(db);
    if syntax::testing::invariants_enabled()
        && let Some(stamped) = db.trees().stamped(file, span.stamp)
    {
        assert!(
            span_node(db, file, span).is_some_and(|node| node.subtree() == stamped),
            "the stamp of an item names another node's syntax"
        );
    }
    span.stamp
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub struct ItemSpan<'db> {
    pub item: Item<'db>,
    pub range: TextRange,
    /// The defined name's range, read with the item's identity from the same walk.
    pub name_range: Option<TextRange>,
    stamp: SyntaxStamp,
    /// The stamp of the `#:` block attached to the item, [`NO_STAMP`] without one. The block is
    /// a top-level node of its own, so it carries a stamp like the item's.
    annotation_stamp: SyntaxStamp,
}

/// One memoized walk; a per-item lookup would re-classify the file per item.
#[salsa::tracked(returns(ref))]
pub fn item_spans<'db>(db: &'db dyn Db, file: SourceFile) -> Vec<ItemSpan<'db>> {
    let (parse, stamps) = parse_stamped(db, file);
    let root = parse.syntax_node();
    let mut counts: FxHashMap<(ItemKind, Option<Symbol>), u32> = FxHashMap::default();
    let mut spans = Vec::new();
    let mut previous_annotation: Option<(TextRange, SyntaxStamp)> = None;
    for (node, &stamp) in root.children().zip(stamps.iter()) {
        if node.kind() == SyntaxKind::ANNOTATION {
            previous_annotation = Some((node.text_range(), stamp));
            continue;
        }
        if !is_expression_kind(node.kind()) && node.kind() != SyntaxKind::ERROR {
            continue;
        }
        let annotation_stamp = match (attached_annotation(&node), previous_annotation) {
            (Some(block), Some((range, stamp))) if block.text_range() == range => stamp,
            _ => NO_STAMP,
        };
        let (kind, name, name_range) = match top_level_definition(&node) {
            Some(definition) => {
                // A jump to a definition lands on this range, so it is the name's own token. A
                // quoted name may itself start or end with a quote character, so the check also
                // strips exactly one pair.
                debug_assert!(
                    node.text_range().contains_range(definition.name_range)
                        && file
                            .text(db)
                            .get(std::ops::Range::<usize>::from(definition.name_range))
                            .is_some_and(|spelled| {
                                spelled.contains('\\')
                                    || spelled.trim_matches(['`', '"', '\'']) == definition.name
                                    || spelled.get(1..spelled.len().saturating_sub(1))
                                        == Some(definition.name.as_str())
                            }),
                    "the name range {:?} of `{}` does not spell it",
                    definition.name_range,
                    definition.name
                );
                (
                    definition.kind,
                    Some(Symbol::new(&definition.name)),
                    Some(definition.name_range),
                )
            }
            None => (ItemKind::Statement, None, None),
        };
        let disambiguator = {
            let counter = counts.entry((kind, name)).or_insert(0);
            let current = *counter;
            *counter += 1;
            current
        };
        spans.push(ItemSpan {
            item: Item::new(db, file, kind, name, None, disambiguator),
            range: node.text_range(),
            name_range,
            stamp,
            annotation_stamp,
        });
    }
    spans
}

/// The sparse nodes the per-file passes look for, in preorder, from one walk of the tree:
/// each pass reading the tree itself would walk every node once per pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct SyntaxSites(Vec<SyntaxSite>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SyntaxSite {
    kind: SyntaxKind,
    range: TextRange,
    roles: u8,
}

/// What a recorded site is to the passes that read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteRole {
    /// A `#:` block.
    Annotation,
    TypeDefinition,
    /// A `#:` block or an inline type definition: everything that can declare a type.
    Declaration,
    /// A record, tuple, tag or `match`, which R cannot run.
    RySyntax,
    /// A node carrying an inline annotation, as [`annotations::is_inline_site_ref`].
    InlineSite,
    /// An inline annotation itself, as [`syntax::is_inline_annotation_kind`].
    InlineAnnotation,
    /// An inline annotation that names one of ry's own types, as [`names_ry_type`].
    RyTypeAnnotation,
    /// The file or a brace body with a `#:` block among its statements.
    AnnotatedSequence,
    /// A call that attaches a namespace, as [`metadata::is_attach_call_ref`].
    AttachCall,
}

impl SiteRole {
    fn bit(self) -> u8 {
        match self {
            SiteRole::InlineSite => 1,
            SiteRole::InlineAnnotation => 2,
            SiteRole::AnnotatedSequence => 4,
            SiteRole::AttachCall => 8,
            SiteRole::RyTypeAnnotation => 16,
            SiteRole::Annotation
            | SiteRole::TypeDefinition
            | SiteRole::Declaration
            | SiteRole::RySyntax => 0,
        }
    }

    fn holds(self, site: &SyntaxSite) -> bool {
        match self {
            SiteRole::Annotation => site.kind == SyntaxKind::ANNOTATION,
            SiteRole::TypeDefinition => site.kind == SyntaxKind::TYPE_DEFINITION,
            SiteRole::Declaration => matches!(
                site.kind,
                SyntaxKind::ANNOTATION | SyntaxKind::TYPE_DEFINITION
            ),
            SiteRole::RySyntax => is_ry_syntax(site.kind),
            SiteRole::InlineSite
            | SiteRole::InlineAnnotation
            | SiteRole::RyTypeAnnotation
            | SiteRole::AnnotatedSequence
            | SiteRole::AttachCall => site.roles & self.bit() != 0,
        }
    }
}

impl SyntaxSites {
    pub fn any(&self, role: SiteRole) -> bool {
        self.0.iter().any(|site| role.holds(site))
    }

    /// The sites with `role` as nodes of `root`, the tree the sites were recorded from.
    pub fn nodes(&self, root: &SyntaxNode, role: SiteRole) -> Vec<SyntaxNode> {
        self.0
            .iter()
            .filter(|site| role.holds(site))
            .map(|site| match syntax::node_at(root, site.kind, site.range) {
                Some(node) => node,
                None => panic!(
                    "a recorded syntax site at {:?} is not in its tree",
                    site.range
                ),
            })
            .collect()
    }
}

#[salsa::tracked(returns(ref))]
pub fn file_syntax_sites(db: &dyn Db, file: SourceFile) -> SyntaxSites {
    let parse = parse(db, file);
    let root = parse.tree().root();
    let mut sites = Vec::new();
    // Almost no node is a site, so the walk visits only the kinds that can carry a role, and
    // a kind that needs a child to qualify only in a file that has such a child somewhere.
    // An untyped file then visits little more than its calls.
    let typed = root.any_kind(|kind| {
        matches!(
            kind,
            SyntaxKind::TYPE_ASCRIPTION | SyntaxKind::TYPE_BINDER_LIST | SyntaxKind::RETURN_TYPE
        )
    });
    let annotated = root.any_kind(|kind| kind == SyntaxKind::ANNOTATION);
    let candidate = |kind: SyntaxKind| match kind {
        SyntaxKind::BINARY_EXPR | SyntaxKind::FUNCTION_DEF => typed,
        SyntaxKind::BRACE_EXPR | SyntaxKind::SOURCE_FILE | SyntaxKind::ARGUMENT_LIST => annotated,
        SyntaxKind::TYPE_DEFINITION
        | SyntaxKind::NEW_EXPR
        | SyntaxKind::CALL_EXPR
        | SyntaxKind::ANNOTATION
        | SyntaxKind::TYPE_ASCRIPTION
        | SyntaxKind::RETURN_TYPE
        | SyntaxKind::NEW_TYPE
        | SyntaxKind::PURE_MARKER
        | SyntaxKind::TYPE_BINDER_LIST => true,
        _ => is_ry_syntax(kind),
    };
    for node in root.descendants_of_kind(candidate) {
        let kind = node.kind();
        let mut roles = 0;
        let site = match kind {
            SyntaxKind::TYPE_DEFINITION
            | SyntaxKind::NEW_EXPR
            | SyntaxKind::BINARY_EXPR
            | SyntaxKind::FUNCTION_DEF
                if annotations::is_inline_site_ref(node) =>
            {
                roles |= SiteRole::InlineSite.bit();
                true
            }
            SyntaxKind::CALL_EXPR if metadata::is_attach_call_ref(node) => {
                roles |= SiteRole::AttachCall.bit();
                true
            }
            SyntaxKind::ANNOTATION => true,
            _ => is_ry_syntax(kind),
        };
        if syntax::is_inline_annotation_kind(kind, node.parent().map(NodeRef::kind)) {
            roles |= SiteRole::InlineAnnotation.bit();
            if names_ry_type(node) {
                roles |= SiteRole::RyTypeAnnotation.bit();
            }
        }
        if (node == root || kind == SyntaxKind::BRACE_EXPR || kind == SyntaxKind::ARGUMENT_LIST)
            && node.has_child(SyntaxKind::ANNOTATION)
        {
            roles |= SiteRole::AnnotatedSequence.bit();
        }
        if site || roles != 0 {
            sites.push(SyntaxSite {
                kind,
                range: node.range(),
                roles,
            });
        }
    }
    SyntaxSites(sites)
}

/// Whether the inline annotation `node` names one of ry's own types: a ry number, `Str`, `Bool`,
/// a standard library collection or `Result`, a `Record{...}` or `Tuple{...}`, or a tag. R's
/// `list{...}` shares the record's syntax and an R class may be called `Record`, so a record or
/// tuple counts by its head. Names count by spelling alone, which keeps this a syntax fact that
/// no attached package or stub edit invalidates.
fn names_ry_type(node: NodeRef<'_>) -> bool {
    node.descendants().any(|child| match child.kind() {
        SyntaxKind::TYPE_TAG => true,
        SyntaxKind::TYPE_RECORD | SyntaxKind::TYPE_TUPLE => child
            .first_token()
            .is_some_and(|head| matches!(head.text(), "Record" | "Tuple")),
        SyntaxKind::TYPE_REF | SyntaxKind::TYPE_APPLY => child.first_token().is_some_and(|head| {
            let name = head.text();
            NativeScalar::from_name(name).is_some()
                || matches!(name, "List" | "Dict" | "Set" | "Result")
        }),
        _ => false,
    })
}

/// Every `#:` block of the file lowered once, in source order. The diagnostics, the type
/// declaration walks and the typing directive all read lowered blocks, and lowering is the
/// costly step, so they share this memo instead of each lowering the same block again.
#[salsa::tracked(returns(ref))]
pub fn file_comment_annotations<'db>(
    db: &'db dyn Db,
    file: SourceFile,
) -> Vec<(u32, annotations::Annotation<'db>)> {
    let root = parse(db, file).syntax_node();
    file_syntax_sites(db, file)
        .nodes(&root, SiteRole::Annotation)
        .iter()
        .map(|node| {
            (
                u32::from(node.text_range().start()),
                annotations::lower_annotation(db, node),
            )
        })
        .collect()
}

/// The lowering of a `#:` block from the file's own tree, through [`file_comment_annotations`].
pub fn comment_annotation<'db>(
    db: &'db dyn Db,
    file: SourceFile,
    node: &SyntaxNode,
) -> Option<&'db annotations::Annotation<'db>> {
    let annotations = file_comment_annotations(db, file);
    let start = u32::from(node.text_range().start());
    let index = annotations
        .binary_search_by_key(&start, |(offset, _)| *offset)
        .ok()?;
    annotations.get(index).map(|(_, annotation)| annotation)
}

/// Whether the parse `root` holds anything analysis decides: an inline or comment annotation,
/// a `# typing:` directive, a record, tuple, list, tag or `match`, a suffixed number, or a
/// native function call such as `List.range(1, 10)`. Missing one of these leaves an `I64`
/// literal an R double at run time, so the test errs toward analysis. It reads the tree's kind
/// column once, and the text only of comments and names, so a host runs it on every file R
/// parses.
pub fn has_ry_syntax(root: &SyntaxNode) -> bool {
    root.node_ref().any_element(|kind, token| match kind {
        SyntaxKind::ANNOTATION_MARKER | SyntaxKind::SUFFIXED_NUMBER => true,
        SyntaxKind::COMMENT => token.is_some_and(|token| {
            token
                .text()
                .trim_start_matches('#')
                .trim_start()
                .starts_with("typing:")
        }),
        SyntaxKind::IDENT => token.is_some_and(|token| stubs::is_native_function(token.text())),
        // The kind column has no parents, so a binder list counts wherever it sits: outside a
        // function's it is in a type definition or a `#:` comment anyway.
        _ => {
            is_ry_syntax(kind)
                || syntax::is_inline_annotation_kind(kind, Some(SyntaxKind::FUNCTION_DEF))
        }
    })
}

/// Whether a node of `kind` builds a ry value: a record, tuple, list, tag or `match`.
pub fn is_ry_syntax(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::RECORD_EXPR
            | SyntaxKind::TUPLE_EXPR
            | SyntaxKind::ARRAY_EXPR
            | SyntaxKind::TAG_EXPR
            | SyntaxKind::MATCH_EXPR
    )
}

/// Absolute offsets, for the rendering edge and position-addressed IDE features
/// only; derived per-item values must use `item_syntax` to keep cutting off.
pub fn item_node<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<SyntaxNode> {
    span_node(db, *item.file(db), item_span(db, item)?)
}

fn item_span<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<&'db ItemSpan<'db>> {
    let file = *item.file(db);
    let index = *item_tree_positions(db, file).get(&item.as_id())?;
    item_spans(db, file).get(index as usize)
}

fn span_node(db: &dyn Db, file: SourceFile, span: &ItemSpan<'_>) -> Option<SyntaxNode> {
    // Descend by range: a linear child walk per item is quadratic in statements.
    parse(db, file)
        .syntax_node()
        .child_or_token_at_range(span.range)
        .and_then(|element| element.into_node())
        .filter(|node| node.text_range() == span.range)
}

/// Where each item stands in its file's [`item_tree`], which is also its place in
/// [`item_spans`], keyed by the item's id. It reads the tree, so an edit inside a body
/// leaves it standing.
#[salsa::tracked(returns(ref))]
fn item_tree_positions(db: &dyn Db, file: SourceFile) -> SortedMap<salsa::Id, u32> {
    (0_u32..)
        .zip(item_tree(db, file))
        .map(|(index, item)| (item.as_id(), index))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub struct ItemSyntax(pub Arc<Tree>);

impl ItemSyntax {
    /// Offsets start at 0 (item-relative).
    pub fn syntax_node(&self) -> SyntaxNode {
        SyntaxNode::new_root(self.0.clone())
    }
}

/// Derived from the item's subtree only. An edit elsewhere in the file lowers the item again,
/// the module comes out equal, and everything downstream of it cuts off.
#[salsa::tracked(returns(ref))]
pub fn item_hir<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<hir::Module> {
    let node = item_syntax(db, item)?.syntax_node();
    let module = hir::lower_item(&node);
    debug_assert!(
        module
            .ranges()
            .all(|range| node.text_range().contains_range(range)),
        "an expression lies outside its item {:?}",
        node.text_range()
    );
    Some(module)
}

#[salsa::tracked(returns(ref))]
pub fn item_naming<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<naming::ItemNaming> {
    let module = item_hir(db, item).as_ref()?;
    let no_masked_verbs = stubs::SymbolMap::default();
    let masked_verbs = stubs::stubs(db).map_or(&no_masked_verbs, |library| &library.masked);
    let file = *item.file(db);
    let files = ProjectFiles::try_get(db);
    let is_member = |class: RefClassKey, member: Symbol| match files {
        _ if class == RefClassKey::R6 => ref_class_binds(&RefClassIndex::default(), class, member),
        Some(files) => *project_ref_class_binds(db, files, class, member),
        None => ref_class_binds(file_ref_classes(db, file), class, member),
    };
    let naming = naming::resolve_item(module, masked_verbs, &is_member);
    // The item's own range is its widest expression: reading the syntax here would tie the
    // names to the item's stamp.
    debug_assert!(
        {
            let extent = module.ranges().reduce(TextRange::cover);
            naming
                .bindings
                .values()
                .all(|info| extent.is_some_and(|extent| extent.contains_range(info.range)))
        },
        "a binding lies outside its item"
    );
    Some(naming)
}

/// The Reference Classes a file defines, keyed by class name, with the members that
/// `Gen$methods(...)` and `Gen$fields(...)` add kept under the generator's name until a
/// `Gen <- setRefClass("Name", ...)` ties the two together.
#[derive(Debug, Default, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub struct RefClassIndex {
    classes: BTreeMap<Symbol, RefClassMembers>,
    generators: BTreeMap<Symbol, Symbol>,
    generator_members: BTreeMap<Symbol, BTreeSet<Symbol>>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, salsa::SalsaValue)]
struct RefClassMembers {
    members: BTreeSet<Symbol>,
    contains: Vec<Symbol>,
}

impl RefClassIndex {
    fn extend(&mut self, other: &RefClassIndex) {
        for (class, members) in &other.classes {
            let entry = self.classes.entry(*class).or_default();
            entry.members.extend(members.members.iter().copied());
            entry.contains.extend(members.contains.iter().copied());
        }
        self.generators.extend(
            other
                .generators
                .iter()
                .map(|(generator, class)| (*generator, *class)),
        );
        for (generator, members) in &other.generator_members {
            self.generator_members
                .entry(*generator)
                .or_default()
                .extend(members.iter().copied());
        }
    }
}

#[salsa::tracked(returns(ref))]
pub fn file_ref_classes(db: &dyn Db, file: SourceFile) -> RefClassIndex {
    let mut index = RefClassIndex::default();
    for span in item_spans(db, file) {
        let Some(module) = item_hir(db, span.item) else {
            continue;
        };
        for id in module.expression_ids() {
            if let ExpressionKind::Assign { target, value, .. } = module.kind(id)
                && let ExpressionKind::NameRef(generator) = module.kind(*target)
                && let Some(naming::RefClassDefinition {
                    key: RefClassKey::Class(class),
                    ..
                }) = naming::ref_class_definition(module, *value)
            {
                index.generators.insert(*generator, class);
            }
            let Some(definition) = naming::ref_class_definition(module, id) else {
                continue;
            };
            let members = definition
                .fields
                .iter()
                .copied()
                .chain(definition.methods.iter().map(|(name, _)| *name));
            match definition.key {
                RefClassKey::R6 => {}
                RefClassKey::Class(class) => {
                    let entry = index.classes.entry(class).or_default();
                    entry.members.extend(members);
                    entry.contains.extend(definition.contains);
                }
                RefClassKey::Generator(generator) => {
                    index
                        .generator_members
                        .entry(generator)
                        .or_default()
                        .extend(members);
                }
            }
        }
    }
    index
}

/// Unioned once per project; reads go through [`project_ref_class_binds`], so an edit to a
/// class re-checks only the items whose answers change.
#[salsa::tracked(returns(ref))]
fn project_ref_classes(db: &dyn Db, files: ProjectFiles) -> RefClassIndex {
    let mut index = RefClassIndex::default();
    for &file in files.files(db).iter() {
        index.extend(file_ref_classes(db, file));
    }
    index
}

#[salsa::tracked]
fn project_ref_class_binds(
    db: &dyn Db,
    files: ProjectFiles,
    class: RefClassKey,
    member: Symbol,
) -> bool {
    ref_class_binds(project_ref_classes(db, files), class, member)
}

/// Every Reference Class object inherits these from `envRefClass`, and `.self` is the object.
const REF_CLASS_BUILTINS: [&str; 14] = [
    ".self",
    "callSuper",
    "copy",
    "export",
    "field",
    "getClass",
    "getRefClass",
    "import",
    "initFields",
    "methods",
    "show",
    "trace",
    "untrace",
    "usingMethods",
];

/// A class whose generator or superclass this project does not define binds every name,
/// because its members are out of sight and reporting them would be guesswork.
fn ref_class_binds(index: &RefClassIndex, class: RefClassKey, member: Symbol) -> bool {
    let (start, generator) = match class {
        RefClassKey::R6 => return matches!(member.as_str(), "self" | "private" | "super"),
        _ if REF_CLASS_BUILTINS.contains(&member.as_str()) => return true,
        RefClassKey::Class(class) => (class, None),
        RefClassKey::Generator(generator) => match index.generators.get(&generator) {
            Some(&class) => (class, Some(generator)),
            None => return true,
        },
    };
    if generator
        .and_then(|generator| index.generator_members.get(&generator))
        .is_some_and(|members| members.contains(&member))
    {
        return true;
    }
    let mut pending = vec![start];
    let mut visited = BTreeSet::new();
    while let Some(class) = pending.pop() {
        if !visited.insert(class) {
            continue;
        }
        let Some(members) = index.classes.get(&class) else {
            if class != "envRefClass" {
                return true;
            }
            continue;
        };
        if members.members.contains(&member)
            || index
                .generators
                .iter()
                .filter(|(_, generated)| **generated == class)
                .any(|(generator, _)| {
                    index
                        .generator_members
                        .get(generator)
                        .is_some_and(|members| members.contains(&member))
                })
        {
            return true;
        }
        pending.extend(members.contains.iter().copied());
    }
    false
}

/// Recognized structurally by the checker rather than through the stub corpus.
const BUILTIN_GLOBAL_NAMES: &[&str] = &["c", "list", "switch", "return", "stop"];

/// Whether a name resolves to a package definition, a stub declaration or a checker builtin.
/// The caller holds the stubs and answers whether the package binds the name from maps it
/// fetched once.
pub(crate) fn package_scheme_exists_in(
    db: &dyn Db,
    library: Option<&stubs::StubLibrary<'_>>,
    name: Symbol,
    package_binds: impl FnOnce(&str) -> bool,
) -> bool {
    if BUILTIN_GLOBAL_NAMES.contains(&name.as_str()) || package_binds(name.as_str()) {
        return true;
    }
    library.is_some_and(|library| {
        (library.schemes.contains_key(name) || library.known_exports.contains(name))
            && !stubs::outside_prelude(db, library, name)
    })
}

/// The item's `#:` block, item-relative like [`item_syntax`]. Like it, the read depends on a
/// stamp alone ([`item_annotation_stamp`]), so an edit to one block runs again only the readers
/// of that block's item.
pub fn item_annotation_syntax<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<ItemSyntax> {
    let stamp = item_annotation_stamp(db, item);
    if stamp == NO_STAMP {
        return None;
    }
    let tree = match db.trees().stamped(*item.file(db), stamp) {
        Some(tree) => tree,
        None => attached_annotation(&item_node(db, item)?)?.subtree(),
    };
    Some(ItemSyntax(Arc::new(tree)))
}

/// The stamp of the item's `#:` block, [`NO_STAMP`] without one. It runs again for every item
/// of an edited file and comes out equal for each item whose block the edit left alone.
#[salsa::tracked(returns(copy))]
fn item_annotation_stamp<'db>(db: &'db dyn Db, item: Item<'db>) -> SyntaxStamp {
    let Some(span) = item_span(db, item) else {
        return NO_STAMP;
    };
    let file = *item.file(db);
    if syntax::testing::invariants_enabled()
        && let Some(stamped) = db.trees().stamped(file, span.annotation_stamp)
    {
        assert!(
            span_node(db, file, span)
                .and_then(|node| attached_annotation(&node))
                .is_some_and(|block| block.subtree() == stamped),
            "the annotation stamp of an item names another node's syntax"
        );
    }
    span.annotation_stamp
}

/// An item's lowered annotations, item-relative like `item_syntax`.
#[derive(Debug, Clone, PartialEq, Eq, Default, salsa::SalsaValue)]
pub struct ItemAnnotations<'db> {
    /// The root's `#:` block merged with the root statement's inline annotation.
    // Boxed: most items carry no annotation, and the memo would otherwise reserve a full
    // `Annotation` per item.
    pub root: Option<Box<annotations::Annotation<'db>>>,
    /// Annotations attached below the root, keyed by HIR id: each annotated statement's
    /// `#:` block merged with its inline annotation, plus the signature of every function
    /// literal no statement claims, such as one passed as an argument.
    pub expressions: Box<[(hir::ExprId, annotations::Annotation<'db>)]>,
}

/// Memoized so the checker reads lowered annotations instead of the item's tree: once
/// lowering is done, nothing on the check path needs syntax.
#[salsa::tracked(returns(ref))]
pub fn item_annotations<'db>(db: &'db dyn Db, item: Item<'db>) -> ItemAnnotations<'db> {
    ItemAnnotations {
        root: root_annotation(db, item).map(Box::new),
        expressions: expression_annotations(db, item).into_boxed_slice(),
    }
}

fn root_annotation<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<annotations::Annotation<'db>> {
    let written = written_root_annotation(db, item);
    if written
        .as_ref()
        .is_some_and(|annotation| annotation.declared.is_some() || !annotation.errors.is_empty())
    {
        return written;
    }
    let Some(declared) = package_hook_signature(db, item) else {
        return written;
    };
    Some(annotations::Annotation {
        declared: Some(declared),
        ..written.unwrap_or_default()
    })
}

fn written_root_annotation<'db>(
    db: &'db dyn Db,
    item: Item<'db>,
) -> Option<annotations::Annotation<'db>> {
    let block = item_annotation_syntax(db, item).map(|syntax| syntax.syntax_node());
    let comment = block
        .as_ref()
        .map(|block| annotations::lower_annotation(db, block));
    let root = item_syntax(db, item)?.syntax_node();
    let site = annotations::statement_inline_site(&root);
    let inline_enabled = site.is_some() && inline_annotations_enabled(db);
    let mut annotation = match site.filter(|_| inline_enabled) {
        Some(site) => {
            let inline = annotations::lower_inline_annotation(db, &site);
            annotations::merge_annotations(db, comment, Some(inline), Some(&site))
        }
        None => comment,
    }?;
    annotation.written_signature =
        annotations::has_written_signature(&root, block.as_ref(), inline_enabled);
    Some(annotation)
}

/// R calls a package file's `.onLoad` and `.onAttach` with two character arguments, and
/// `.onUnload`, `.onDetach` and `.Last.lib` with one, so an unannotated hook is typed as if it
/// declared that. R passes them by position, so the hook's own formal names are kept, `...`
/// takes whatever is left, and a formal past the passed ones is optional.
fn package_hook_signature<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<types::TypeScheme<'db>> {
    if *item.kind(db) != ItemKind::Function
        || item.parent(db).is_some()
        || *item.file(db).kind(db) != DocumentKind::Package
    {
        return None;
    }
    let passed = match item.name(db)?.as_str() {
        ".onLoad" | ".onAttach" => 2,
        ".onUnload" | ".onDetach" | ".Last.lib" => 1,
        _ => return None,
    };
    let root = item_syntax(db, item)?.syntax_node();
    let function = root
        .descendants()
        .find(|node| node.kind() == SyntaxKind::FUNCTION_DEF)?;
    let mut parameters = Vec::new();
    let mut takes_rest = false;
    for (position, formal) in formals(&function).iter().enumerate() {
        if formal.name == "..." {
            parameters.push("...: Any".to_owned());
            takes_rest = true;
            break;
        }
        let plain = formal
            .name
            .chars()
            .all(|character| character.is_alphanumeric() || character == '_' || character == '.');
        if !plain {
            return None;
        }
        // `if (!missing(pkgname))` lets a developer call the hook by hand without arguments.
        let optional = formal.has_default || tests_missing(&function, &formal.name);
        parameters.push(if position < passed && !optional {
            format!("{}: character", formal.name)
        } else if position < passed {
            format!("[{}]: character", formal.name)
        } else {
            format!("[{}]: Any", formal.name)
        });
    }
    // A hook that cannot take the arguments R passes fails when R calls it, not when it is typed.
    if !takes_rest && parameters.len() < passed {
        return None;
    }
    stubs::lower_type_text(db, &format!("fn({}) -> Any", parameters.join(", ")))
}

/// Whether the function's text contains `missing(name)`.
fn tests_missing(function: &SyntaxNode, name: &str) -> bool {
    let tokens: Vec<_> = function
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| !token.kind().is_trivia())
        .collect();
    tokens.windows(4).any(|window| {
        let [missing, open, argument, close] = window else {
            return false;
        };
        missing.text() == "missing"
            && open.text() == "("
            && argument.text().trim_matches('`') == name
            && close.text() == ")"
    })
}

fn expression_annotations<'db>(
    db: &'db dyn Db,
    item: Item<'db>,
) -> Vec<(hir::ExprId, annotations::Annotation<'db>)> {
    let Some(syntax) = item_syntax(db, item) else {
        return Vec::new();
    };
    let Some(module) = item_hir(db, item) else {
        return Vec::new();
    };
    let root = syntax.syntax_node();
    // Each annotated statement once, in source order, with its `#:` block if it has one.
    let mut targets: Vec<(SyntaxNode, Option<SyntaxNode>)> = Vec::new();
    let mut parents: Vec<SyntaxNode> = Vec::new();
    // Most items carry no annotation at all, and a scan of the kind column proves that far
    // faster than the walk below.
    if !root.node_ref().any_kind(annotations::may_mark_site) {
        return Vec::new();
    }
    // One walk for both kinds of site; the item tree is position-free, so the file's
    // recorded sites cannot stand in for it.
    let (comments, inline_sites): (Vec<SyntaxNode>, Vec<SyntaxNode>) =
        matching_nodes(&root, |node, _| {
            node.kind() == SyntaxKind::ANNOTATION || annotations::is_inline_site_ref(node)
        })
        .into_iter()
        .partition(|node| node.kind() == SyntaxKind::ANNOTATION);
    for node in comments {
        if let Some(parent) = node.parent()
            && !parents.contains(&parent)
        {
            parents.push(parent);
        }
    }
    for parent in parents {
        for (annotation, target) in statement_annotations(&parent) {
            if let AnnotationTarget::Attached(target) = target {
                targets.push((target, Some(annotation)));
            }
        }
    }
    let inline_enabled = !inline_sites.is_empty() && inline_annotations_enabled(db);
    if inline_enabled {
        for site in inline_sites {
            // A signature belongs to the statement assigning its function, unless that
            // statement types its binding itself.
            let statement = site
                .parent()
                .filter(|parent| annotations::statement_inline_site(parent).as_ref() == Some(&site))
                .unwrap_or(site);
            if statement == root || targets.iter().any(|(target, _)| *target == statement) {
                continue;
            }
            targets.push((statement, None));
        }
    }
    // The item's own `#:` block is outside its tree, so its signature's type parameters come
    // from the block itself.
    let outer = item_annotation_syntax(db, item)
        .map(|block| annotations::block_type_parameters(db, &block.syntax_node()))
        .unwrap_or_default();
    let mut attachments = Vec::new();
    for (statement, comment) in targets {
        let range = hir::significant_range(&statement);
        let Some(index) = module.ranges().position(|candidate| candidate == range) else {
            continue;
        };
        let written_signature =
            annotations::has_written_signature(&statement, comment.as_ref(), inline_enabled);
        let comment =
            comment.map(|comment| annotations::lower_annotation_within(db, &comment, &outer));
        let site = annotations::statement_inline_site(&statement).filter(|_| inline_enabled);
        let inline = site
            .as_ref()
            .map(|site| annotations::lower_inline_annotation_within(db, site, &outer));
        let Some(mut lowered) = annotations::merge_annotations(db, comment, inline, site.as_ref())
        else {
            continue;
        };
        lowered.written_signature = written_signature;
        if lowered.declared.is_none() && lowered.new_nominal.is_none() && !lowered.trusted {
            continue;
        }
        attachments.push((hir::ExprId::new(index), lowered));
    }
    attachments
}

/// Settings that change what the analysis means rather than which findings a host
/// publishes. Unset, every setting takes its default.
#[salsa::input(singleton, debug)]
pub struct AnalysisSettings {
    /// `[check] inline-annotations`. Off, inline annotations type nothing.
    pub inline_annotations: bool,
    /// `[check] strict`: whether a file without a `# typing:` directive is strict. Only a
    /// strict file's checks record the undetermined origins strict mode reports, which in
    /// untyped code are about one per expression.
    pub strict: bool,
    /// `[check] prelude`. Off, the standard library's names resolve only as `std::Name`.
    pub prelude: bool,
}

/// Whether the standard library's names are in scope bare. Unset settings keep the prelude.
pub fn prelude_enabled(db: &dyn Db) -> bool {
    AnalysisSettings::try_get(db).is_none_or(|settings| *settings.prelude(db))
}

/// Read only where an inline annotation exists, so a project without any never
/// depends on the setting.
pub fn inline_annotations_enabled(db: &dyn Db) -> bool {
    AnalysisSettings::try_get(db).is_none_or(|settings| *settings.inline_annotations(db))
}

/// Whether `file` is strict. Its `# typing:` directive decides, and a file without one takes
/// `default`, which is where the readers differ: the analysis takes `[check] strict`, and a
/// package load takes the package's setting.
pub fn file_follows_strict(db: &dyn Db, file: SourceFile, default: impl FnOnce() -> bool) -> bool {
    match file_typing_mode(db, file) {
        Some(mode) => *mode == TypingMode::Strict,
        None => default(),
    }
}

/// [`file_follows_strict`] under `[check] strict`. Unset settings count as strict, so a host
/// that installs none still sees every origin [`diagnostics::strict_diagnostics`] reports.
pub fn file_is_strict(db: &dyn Db, file: SourceFile) -> bool {
    file_follows_strict(db, file, || {
        AnalysisSettings::try_get(db).is_none_or(|settings| *settings.strict(db))
    })
}

/// Whether a literal bound outside any function in `file` is a ry value: the file is strict,
/// builds a ry value (a record, tuple, tag, `List` or `match`), or has an inline annotation that
/// names one of ry's own types. An annotation written in R's types alone leaves the file R code
/// that behaves like its erasure.
#[salsa::tracked]
pub fn file_holds_ry_values(db: &dyn Db, file: SourceFile) -> bool {
    // Unlike `file_is_strict`, a host with no settings does not count as strict here, because
    // this changes types rather than only reporting origins.
    let strict = file_follows_strict(db, file, || {
        AnalysisSettings::try_get(db).is_some_and(|settings| *settings.strict(db))
    });
    if strict {
        return true;
    }
    let sites = file_syntax_sites(db, file);
    sites.any(SiteRole::RySyntax)
        || sites.any(SiteRole::RyTypeAnnotation)
        || session::holds_ry_values(db, file)
}

/// One rewrite the code ry's runtime runs needs, because R would read the text with a type other
/// than the one the checker gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Elaboration {
    /// An unsuffixed number literal the checker typed as `I64`, which R reads as a `double`.
    I64Literal(TextRange),
    /// An expression whose type only the checker knows and the runtime needs
    /// (`ItemCheck::checked_types`): a list the runtime may build empty, a dictionary built from
    /// no entries, or a `Num.from_r`.
    CheckedType(TextRange, CheckedType),
    /// A one-line type in a function's signature, spelled as the checker reads it: with every
    /// alias expanded and a nominal type replaced by its representation, so that the runtime
    /// reads it without the type definitions ([`canonical_annotation`]).
    Annotation(TextRange, Box<str>),
}

impl Elaboration {
    pub fn range(&self) -> TextRange {
        match self {
            Elaboration::I64Literal(range)
            | Elaboration::CheckedType(range, _)
            | Elaboration::Annotation(range, _) => *range,
        }
    }
}

/// The rewrites ry's runtime needs in `file`, by start offset and, for nested lists, outermost
/// first.
pub fn file_elaborations(db: &dyn Db, file: SourceFile) -> Vec<Elaboration> {
    let mut elaborations = Vec::new();
    for span in item_spans(db, file) {
        let Some(check) = item_check(db, span.item) else {
            continue;
        };
        if check.i64_literals.is_empty() && check.checked_types.is_empty() {
            continue;
        }
        let Some(module) = item_hir(db, span.item) else {
            continue;
        };
        let offset = span.range.start();
        elaborations.extend(
            check
                .i64_literals
                .iter()
                .map(|&id| Elaboration::I64Literal(module.range(id) + offset)),
        );
        elaborations.extend(
            check
                .checked_types
                .iter()
                .map(|(id, ty)| Elaboration::CheckedType(module.range(*id) + offset, ty.clone())),
        );
    }
    elaborations.extend(signature_elaborations(db, file));
    elaborations.sort_unstable_by_key(|elaboration| {
        let range = elaboration.range();
        (range.start(), std::cmp::Reverse(range.end()))
    });
    elaborations
}

/// The canonical spelling of each type the signatures in `file` write where the runtime reads
/// it ([`syntax::annotation::signature`]) and spell differently, and of each signature declared
/// by a name ([`syntax::annotation::named_signature`]), which the runtime reads once it is a
/// function type written out. A type is left as written when
/// it has no canonical spelling ([`canonical_annotation`]), or when it spans lines, because a
/// rewrite must keep every line where it is.
fn signature_elaborations(db: &dyn Db, file: SourceFile) -> Vec<Elaboration> {
    let inline = inline_annotations_enabled(db);
    let definitions = TypeDefinitions::of(db, file);
    let root = parse(db, file).syntax_node();
    let mut written = Vec::new();
    for function in root
        .descendants()
        .filter(|node| node.kind() == SyntaxKind::FUNCTION_DEF)
    {
        let signature = syntax::annotation::signature(&function, inline);
        written.extend(signature.formals.into_iter().flatten().chain(signature.ret));
        written.extend(syntax::annotation::named_signature(&function, inline));
    }
    written.sort_unstable_by_key(|node| node.text_range().start());
    written.dedup_by_key(|node| node.text_range());
    written
        .into_iter()
        .filter(|node| !node.text().contains('\n'))
        .filter_map(|node| {
            let text = canonical_annotation(db, definitions, &node)?;
            (text != node.text()).then(|| Elaboration::Annotation(node.text_range(), text.into()))
        })
        .collect()
}

/// The canonical spelling of the written type `node`: the type the checker reads, with every
/// alias expanded and every nominal type of the project replaced by its representation,
/// printed by [`diagnostics::TypeRenderer`]. `None` when that type is not closed (it holds a
/// type parameter, an `Unknown` or a name with no definition), when its spelling would be
/// unreasonably long, or when reading the printed text back as a parameter's or a result's
/// type gives another type, so that a rewrite never changes what the checker declared.
pub fn canonical_annotation<'db>(
    db: &'db dyn Db,
    definitions: TypeDefinitions<'db>,
    node: &SyntaxNode,
) -> Option<String> {
    canonical_spelling(db, definitions, annotations::lower_written_type(db, node)?)
}

/// [`canonical_annotation`] of the type `ty` the checker lowered from a written one.
pub(crate) fn canonical_spelling<'db>(
    db: &'db dyn Db,
    definitions: TypeDefinitions<'db>,
    ty: Ty<'db>,
) -> Option<String> {
    let ty = canonical_type(db, definitions, ty)?;
    let text = diagnostics::TypeRenderer::default().render(db, ty);
    for (program, result) in [
        (format!("function(x: {text}) NULL"), false),
        (format!("function() -> {text} NULL"), true),
    ] {
        let reread = syntax::parse(&program);
        if !reread.errors().is_empty() {
            return None;
        }
        let function = reread
            .syntax_node()
            .descendants()
            .find(|node| node.kind() == SyntaxKind::FUNCTION_DEF)?;
        let signature = syntax::annotation::signature(&function, true);
        let written = if result {
            signature.ret
        } else {
            signature.formals.into_iter().next().flatten()
        }
        .filter(|written| written.text() == text)?;
        // The text names a recursive type inside its own representation, so it is read back
        // as written rather than unfolded again.
        let mut table = InferenceTable::default();
        table.definitions = Some(definitions);
        if table.resolve(db, annotations::lower_written_type(db, &written)?) != ty {
            return None;
        }
    }
    Some(text)
}

/// How many types [`canonical_type`] visits before it gives up: unfolding definitions that
/// each name another twice doubles the spelling at every step.
const UNFOLD_BUDGET: usize = 4096;

/// `ty` with its aliases expanded and every nominal type the project defines unfolded to its
/// representation, or `None` when it is not closed or too large to spell. A nominal type of
/// the stubs, such as `List<T>`, is spelled by its name, which the runtime reads, and so is a
/// recursive one inside its own representation, which only a tag's payload can hold.
fn canonical_type<'db>(
    db: &'db dyn Db,
    definitions: TypeDefinitions<'db>,
    ty: Ty<'db>,
) -> Option<Ty<'db>> {
    let mut table = InferenceTable::default();
    table.definitions = Some(definitions);
    let mut budget = UNFOLD_BUDGET;
    let ty = unfold_nominal(
        db,
        definitions,
        &mut table,
        ty,
        &mut Vec::new(),
        &mut budget,
    );
    (budget > 0 && is_closed(db, definitions, ty)).then_some(ty)
}

fn unfold_nominal<'db>(
    db: &'db dyn Db,
    definitions: TypeDefinitions<'db>,
    table: &mut InferenceTable<'db>,
    ty: Ty<'db>,
    unfolding: &mut Vec<types::Name<'db>>,
    budget: &mut usize,
) -> Ty<'db> {
    let ty = table.resolve(db, ty);
    if *budget == 0 {
        return ty;
    }
    *budget -= 1;
    if let TyKind::Named(name, arguments) = ty.kind(db)
        && !unfolding.contains(name)
        && let Some(definition) = definitions.get(db, *name)
        && !definition.alias
        && !matches!(definition.body.kind(db), TyKind::Unknown)
        && !definitions.library().is_some_and(|library| {
            library
                .type_definitions
                .get(name)
                .is_some_and(|stub| std::ptr::eq(stub, definition))
        })
    {
        unfolding.push(*name);
        let representation = infer::apply_definition(db, definition, arguments);
        let unfolded = unfold_nominal(db, definitions, table, representation, unfolding, budget);
        unfolding.pop();
        return unfolded;
    }
    types::map_child_types(db, ty, &mut |child| {
        unfold_nominal(db, definitions, table, child, unfolding, budget)
    })
}

fn is_closed<'db>(db: &'db dyn Db, definitions: TypeDefinitions<'db>, ty: Ty<'db>) -> bool {
    let own = match ty.kind(db) {
        TyKind::Unknown | TyKind::Var(_) | TyKind::Rigid(_) => false,
        // A stub's class with no representation, such as `Expr`, is spelled by its name.
        TyKind::Named(name, _) => {
            definitions.get(db, *name).is_some()
                || stubs::stubs(db).is_some_and(|library| library.nominals.contains(name.text(db)))
        }
        _ => true,
    };
    let mut children = own;
    types::for_each_child_type(db, ty, &mut |child| {
        children &= children && is_closed(db, definitions, child);
    });
    children
}

/// Package files first, in path order; the order decides last-writer-wins winners.
#[salsa::input(singleton, debug)]
pub struct ProjectFiles {
    #[returns(ref)]
    pub files: Vec<SourceFile>,
}

/// The layouts of the project's delimited data files (`.csv`, `.tsv`), keyed by their path
/// relative to the project root with `/` separators. Hosts sniff each file's head with
/// [`sniff::sniff_head`], so `fread("data/prices.csv")` types with the columns the file has.
#[salsa::input(singleton, debug)]
pub struct DataFiles {
    #[returns(ref)]
    pub layouts: BTreeMap<String, sniff::Layout>,
}

#[salsa::interned(debug)]
pub struct DataPath<'db> {
    #[returns(ref)]
    pub text: String,
}

/// Per path, so editing one data file re-checks only the reads of that file: salsa backdates
/// every other path's unchanged layout.
#[salsa::tracked(returns(ref))]
pub fn data_file_layout<'db>(db: &'db dyn Db, path: DataPath<'db>) -> Option<sniff::Layout> {
    let files = DataFiles::try_get(db)?;
    files.layouts(db).get(path.text(db).as_str()).cloned()
}

/// Every project file by its path relative to the project root, with `/` separators. Hosts set
/// it so a literal `source("utils.R")` names the file it reads; without it nothing is followed.
#[salsa::input(singleton, debug)]
pub struct SourcePaths {
    #[returns(ref)]
    pub paths: BTreeMap<String, SourceFile>,
}

/// The literal paths a file passes to `source()` or `sys.source()` that evaluate into the global
/// environment, in source order. A call inside a function counts too, because `source()`
/// evaluates into the global environment unless told otherwise; a call told to evaluate
/// elsewhere does not, because nothing it defines is visible from the global environment.
/// `sys.source()` counts only with `keep.source = TRUE`, because without a source reference the
/// runtime runs its text unelaborated, which the file's typed signatures do not describe.
#[salsa::tracked(returns(ref))]
pub fn file_source_calls(db: &dyn Db, file: SourceFile) -> Vec<String> {
    let mut paths = Vec::new();
    for span in item_spans(db, file) {
        let Some(module) = item_hir(db, span.item) else {
            continue;
        };
        let mut in_function: Option<Vec<u64>> = None;
        for id in module.expression_ids() {
            let ExpressionKind::Call { callee, arguments } = module.kind(id) else {
                continue;
            };
            let callee = match module.kind(*callee) {
                ExpressionKind::NameRef(name) => *name,
                ExpressionKind::Namespace {
                    package: Some(package),
                    name: Some(name),
                    ..
                } if package == "base" => *name,
                _ => continue,
            };
            let (formals, keep_source) = match callee.as_str() {
                "source" => (SOURCE_FORMALS, None),
                "sys.source" => (SYS_SOURCE_FORMALS, Some(SYS_SOURCE_KEEP_SOURCE)),
                _ => continue,
            };
            let values =
                match_hir_arguments(module, &module[arguments], formals, MatchMode::Partial);
            if let Some(keep_source) = keep_source {
                let kept = values[keep_source].is_some_and(|value| {
                    matches!(
                        module.kind(value),
                        ExpressionKind::Literal(hir::LiteralKind::Logical(true))
                    ) || matches!(module.kind(value), ExpressionKind::NameRef(name) if name == "T")
                });
                if !kept {
                    continue;
                }
            }
            let Some(path) = values[0] else {
                continue;
            };
            let ExpressionKind::Literal(hir::LiteralKind::String(text)) = module.kind(path) else {
                continue;
            };
            let global = match values[1].map(|value| environment_kind(module, value)) {
                None | Some(EnvironmentKind::Global) => true,
                Some(EnvironmentKind::Caller) => {
                    let inside = in_function.get_or_insert_with(|| function_bodies(module));
                    let index = id.index();
                    inside
                        .get(index / 64)
                        .is_none_or(|word| word & (1 << (index % 64)) == 0)
                }
                Some(EnvironmentKind::Other) => false,
            };
            if global {
                paths.push(module[text].to_string());
            }
        }
    }
    paths
}

/// Every formal of `source()` and `sys.source()` in R's order, which partial matching of argument
/// names needs: the file is the first, the environment the second.
const SOURCE_FORMALS: &[&str] = &[
    "file",
    "local",
    "echo",
    "print.eval",
    "exprs",
    "spaced",
    "verbose",
    "prompt.echo",
    "max.deparse.length",
    "width.cutoff",
    "deparseCtrl",
    "chdir",
    "catch.aborts",
    "encoding",
    "continue.echo",
    "skip.echo",
    "keep.source",
];
const SYS_SOURCE_FORMALS: &[&str] = &[
    "file",
    "envir",
    "chdir",
    "keep.source",
    "keep.parse.data",
    "toplevel.env",
];
const SYS_SOURCE_KEEP_SOURCE: usize = 3;

/// Result of matching a call's arguments against a formal list under R's rules: exact names
/// first, then unique partial names of unclaimed formals before `...`, then unnamed arguments
/// in order into the open formals before `...`. Unmatched arguments go to `...` when present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedArguments {
    /// For each formal, the supplied argument index matched to it (`...` is always `None`).
    pub formals: Vec<Option<usize>>,
    /// For each supplied argument, what it matched.
    pub targets: Vec<MatchedTarget>,
    /// The first matching error R would signal, if any.
    pub error: Option<MatchError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchedTarget {
    Formal(usize),
    Dots,
    Unmatched,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchError {
    DuplicateFormal(usize),
    AmbiguousPartial(usize),
    UnusedArgument(usize),
}

impl MatchedArguments {
    pub fn formal_at<'a, T>(
        &self,
        formals: &[&str],
        name: &str,
        arguments: &'a [T],
    ) -> Option<&'a T> {
        let index = formals.iter().position(|formal| *formal == name)?;
        self.formals
            .get(index)
            .copied()
            .flatten()
            .and_then(|slot| arguments.get(slot))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchMode {
    /// Full R rules: exact names, unique prefix matching before `...`, then positionals.
    Partial,
    /// Exact names, then positionals; used for truncated formal lists or non-R signatures where
    /// partial matching could bind a name that is ambiguous or absent in the real signature.
    Exact,
}

pub fn match_r_arguments<'a>(
    formals: &[&str],
    arguments: impl IntoIterator<Item = Option<&'a str>>,
    mode: MatchMode,
) -> MatchedArguments {
    let names: SmallVec<[Option<&'a str>; 16]> = arguments.into_iter().collect();
    let dots = formals.iter().position(|formal| *formal == "...");
    let before_dots = dots.unwrap_or(formals.len());
    let mut matched = vec![None; formals.len()];
    let mut targets = vec![MatchedTarget::Unmatched; names.len()];
    let mut error = None;

    for (index, &name) in names.iter().enumerate() {
        let Some(name) = name else { continue };
        if let Some(formal) = formals
            .iter()
            .position(|formal| *formal == name && *formal != "...")
        {
            if matched[formal].is_some() {
                error.get_or_insert(MatchError::DuplicateFormal(formal));
            } else {
                matched[formal] = Some(index);
                targets[index] = MatchedTarget::Formal(formal);
            }
        }
    }

    let exact: SmallVec<[bool; 16]> = matched.iter().map(Option::is_some).collect();
    for (index, &name) in names.iter().enumerate() {
        if targets[index] != MatchedTarget::Unmatched {
            continue;
        }
        let Some(name) = name else { continue };
        if mode == MatchMode::Partial && !name.is_empty() {
            let mut candidates = (0..before_dots)
                .filter(|&formal| !exact[formal] && formals[formal].starts_with(name));
            match (candidates.next(), candidates.next()) {
                (Some(formal), None) => {
                    if matched[formal].is_some() {
                        error.get_or_insert(MatchError::DuplicateFormal(formal));
                    } else {
                        matched[formal] = Some(index);
                        targets[index] = MatchedTarget::Formal(formal);
                    }
                    continue;
                }
                (Some(_), Some(_)) => {
                    error.get_or_insert(MatchError::AmbiguousPartial(index));
                    continue;
                }
                (None, _) => {}
            }
        }
        if dots.is_some() {
            targets[index] = MatchedTarget::Dots;
        } else {
            error.get_or_insert(MatchError::UnusedArgument(index));
        }
    }

    let mut next_open = 0;
    for (index, &name) in names.iter().enumerate() {
        if name.is_some() || targets[index] != MatchedTarget::Unmatched {
            continue;
        }
        while next_open < before_dots && matched[next_open].is_some() {
            next_open += 1;
        }
        if next_open < before_dots {
            matched[next_open] = Some(index);
            targets[index] = MatchedTarget::Formal(next_open);
            next_open += 1;
        } else if dots.is_some() {
            targets[index] = MatchedTarget::Dots;
        } else {
            error.get_or_insert(MatchError::UnusedArgument(index));
        }
    }

    MatchedArguments {
        formals: matched,
        targets,
        error,
    }
}

/// The HIR expression passed for each formal in `formals`, matched under `mode`.
pub(crate) fn match_hir_arguments(
    module: &hir::Module,
    arguments: &[hir::Argument],
    formals: &[&str],
    mode: MatchMode,
) -> Vec<Option<hir::ExprId>> {
    let names: SmallVec<[Option<Symbol>; 16]> = arguments
        .iter()
        .map(|argument| module.argument_name(argument))
        .collect();
    let matched = match_r_arguments(
        formals,
        names.iter().map(|name| name.map(Symbol::as_str)),
        mode,
    );
    matched
        .formals
        .into_iter()
        .map(|slot| slot.and_then(|index| arguments[index].value))
        .collect()
}

/// Matches syntax call arguments strictly under R's rules, returning `None` on any matching error.
pub fn match_syntax_arguments<'a>(
    arguments: &'a [metadata::CallArgument],
    formals: &[&str],
) -> Option<Vec<Option<&'a SyntaxNode>>> {
    let matched = match_r_arguments(
        formals,
        arguments.iter().map(|argument| argument.name.as_deref()),
        MatchMode::Partial,
    );
    if matched.error.is_some() {
        return None;
    }
    Some(
        matched
            .formals
            .into_iter()
            .map(|slot| slot.and_then(|index| arguments[index].value.as_ref()))
            .collect(),
    )
}

enum EnvironmentKind {
    /// An environment a read of the global one sees: `FALSE`, the global or the base one.
    Global,
    /// What `TRUE`, `environment()` and `parent.frame()` name: the global environment at the top
    /// level, and inside a function its frame or its caller's, which the check does not know.
    Caller,
    Other,
}

/// What `source()`'s `local` or `sys.source()`'s `envir` argument names.
fn environment_kind(module: &hir::Module, value: hir::ExprId) -> EnvironmentKind {
    let name = match module.kind(value) {
        ExpressionKind::Literal(hir::LiteralKind::Logical(false)) => {
            return EnvironmentKind::Global;
        }
        ExpressionKind::Literal(hir::LiteralKind::Logical(true)) => return EnvironmentKind::Caller,
        ExpressionKind::NameRef(name) => *name,
        ExpressionKind::Call { callee, arguments } if module[arguments].is_empty() => {
            match module.kind(*callee) {
                ExpressionKind::NameRef(name) => match name.as_str() {
                    "globalenv" | "baseenv" => return EnvironmentKind::Global,
                    "environment" | "parent.frame" => return EnvironmentKind::Caller,
                    _ => return EnvironmentKind::Other,
                },
                _ => return EnvironmentKind::Other,
            }
        }
        _ => return EnvironmentKind::Other,
    };
    // `F` and `T` are `FALSE` and `TRUE` unless code rebinds them, which almost none does.
    match name.as_str() {
        ".GlobalEnv" | "F" => EnvironmentKind::Global,
        "T" => EnvironmentKind::Caller,
        _ => EnvironmentKind::Other,
    }
}

/// A bitset of the expressions inside a function body or default. Lowering allocates an
/// expression after its children, so a walk from the last id down reaches a function before
/// what it contains.
fn function_bodies(module: &hir::Module) -> Vec<u64> {
    let count = module.expression_count();
    let mut inside = vec![0u64; count.div_ceil(64)];
    let contains = |inside: &[u64], index: usize| {
        inside
            .get(index / 64)
            .is_some_and(|word| word & (1 << (index % 64)) != 0)
    };
    for id in module
        .expression_ids()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        if !matches!(module.kind(id), ExpressionKind::Function { .. })
            && !contains(&inside, id.index())
        {
            continue;
        }
        module.for_each_child(id, |child| {
            if let Some(word) = inside.get_mut(child.index() / 64) {
                *word |= 1 << (child.index() % 64);
            }
        });
    }
    inside
}

/// The files a script or test reads through `source()` with a literal path, transitively, each
/// once at the last place it runs, in run order, so that the last file to define a name is the
/// last one listed. A package file is skipped: the namespace already holds every `R/` file.
#[salsa::tracked(returns(ref))]
pub fn sourced_files(db: &dyn Db, file: SourceFile) -> Vec<SourceFile> {
    if *file.kind(db) == DocumentKind::Package || file_source_calls(db, file).is_empty() {
        return Vec::new();
    }
    let paths = SourcePaths::try_get(db).map(|paths| paths.paths(db));
    // Walking the calls from the last to the first and keeping each file's first visit lists
    // every file at its last run once reversed, and a file met again adds nothing new, so the
    // walk is linear even when files share what they source.
    let mut visited = FxHashSet::from_iter([file]);
    let mut reversed = Vec::new();
    walk_sources(db, paths, file, &mut visited, &mut reversed);
    reversed.reverse();
    reversed
}

fn walk_sources(
    db: &dyn Db,
    paths: Option<&BTreeMap<String, SourceFile>>,
    file: SourceFile,
    visited: &mut FxHashSet<SourceFile>,
    reversed: &mut Vec<SourceFile>,
) {
    for target in direct_sources(db, paths, file).into_iter().rev() {
        // Pushing a file before what it sources lists, once reversed, each file after the files
        // it sources, as they finish running, so its own later definitions win.
        if visited.insert(target) {
            reversed.push(target);
            walk_sources(db, paths, target, visited, reversed);
        }
    }
}

/// The file each of `file`'s literal `source()` calls reads, in call order: as the host
/// recorded them, or else through `paths`. A host that does not know the working directory the
/// code runs in tries the sourcing file's own directory and then the project root.
fn direct_sources(
    db: &dyn Db,
    paths: Option<&BTreeMap<String, SourceFile>>,
    file: SourceFile,
) -> Vec<SourceFile> {
    if let Some(sources) = file.sources(db) {
        return sources.to_vec();
    }
    let Some(paths) = paths else {
        return Vec::new();
    };
    let directory = paths
        .iter()
        .find(|(_, candidate)| **candidate == file)
        .and_then(|(path, _)| path.rsplit_once('/'))
        .map(|(directory, _)| directory);
    file_source_calls(db, file)
        .iter()
        .filter_map(|literal| {
            directory
                .and_then(|directory| normalize_relative_path(&format!("{directory}/{literal}")))
                .into_iter()
                .chain(normalize_relative_path(literal))
                .find_map(|candidate| paths.get(&candidate).copied())
        })
        .collect()
}

/// `a/./b/../c.R` as `a/c.R`, or `None` for a path that leaves the project root or does not
/// start inside it.
pub fn normalize_relative_path(path: &str) -> Option<String> {
    if is_absolute_path(path) {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// A path R reads from outside the working directory: from the file system's root, the home
/// directory or a Windows drive.
pub fn is_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    matches!(bytes.first(), Some(b'/' | b'\\' | b'~'))
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

/// The item a sourced file binds `name` with; the last sourced file to bind it wins, as at run
/// time.
pub fn sourced_definition<'db>(
    db: &'db dyn Db,
    file: SourceFile,
    name: Symbol,
) -> Option<Item<'db>> {
    // Most files source nothing, and interning a per-name query for every name such a file
    // reads costs a check more time and memory than the answer is worth.
    if sourced_files(db, file).is_empty() {
        return None;
    }
    *sourced_name_definition(db, file, name)
}

/// Per name, so a sourced file's edit re-checks only the reads whose definition changes.
#[salsa::tracked]
fn sourced_name_definition<'db>(
    db: &'db dyn Db,
    file: SourceFile,
    name: Symbol,
) -> Option<Item<'db>> {
    sourced_files(db, file).iter().rev().find_map(|&sourced| {
        file_definitions(db, sourced)
            .iter()
            .rev()
            .find(|(defined, _)| *defined == name)
            .map(|(_, item)| *item)
    })
}

/// Whether some project file sources `file`, whose bindings are then read elsewhere.
#[salsa::tracked]
pub(crate) fn file_is_sourced(db: &dyn Db, files: ProjectFiles, file: SourceFile) -> bool {
    files
        .files(db)
        .iter()
        .any(|&other| sourced_files(db, other).contains(&file))
}

/// Set by a file's `# typing:` comments and `#: @strict` directives, the last winning.
/// It changes only which diagnostics a host publishes, never inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, salsa::SalsaValue)]
pub enum TypingMode {
    Off,
    On,
    Strict,
}

#[salsa::tracked]
pub fn file_typing_mode(db: &dyn Db, file: SourceFile) -> Option<TypingMode> {
    file_typing_directives(db, file)
        .0
        .or_else(|| session::typing_mode(db, file))
}

/// The mode plus the `typing:` comments with an unrecognized value.
#[salsa::tracked(returns(clone))]
pub fn file_typing_directives(
    db: &dyn Db,
    file: SourceFile,
) -> (Option<TypingMode>, Vec<(TextRange, String)>) {
    let parse = parse(db, file);
    let root = parse.syntax_node();
    let mut mode = None;
    let mut invalid = Vec::new();
    for element in root.children_with_tokens() {
        match element {
            NodeOrToken::Token(token) if token.kind() == SyntaxKind::COMMENT => {
                let Some(rest) = token
                    .text()
                    .trim_start_matches('#')
                    .trim()
                    .strip_prefix("typing:")
                else {
                    continue;
                };
                // The whole remainder up to a trailing `# reason` comment is the value:
                // `typing: on gely` is a typo, not `on`.
                let value = rest.split_once('#').map_or(rest, |(value, _)| value);
                match value.trim() {
                    "off" => mode = Some(TypingMode::Off),
                    "on" => mode = Some(TypingMode::On),
                    "strict" => mode = Some(TypingMode::Strict),
                    other => invalid.push((token.text_range(), other.to_owned())),
                }
            }
            NodeOrToken::Node(node) if node.kind() == SyntaxKind::ANNOTATION => {
                if let Some(strict) =
                    comment_annotation(db, file, &node).and_then(|annotation| annotation.strict)
                {
                    mode = Some(if strict {
                        TypingMode::Strict
                    } else {
                        TypingMode::On
                    });
                }
            }
            _ => {}
        }
    }
    (mode, invalid)
}

#[salsa::tracked(returns(ref))]
pub fn file_type_definitions<'db>(
    db: &'db dyn Db,
    file: SourceFile,
) -> Vec<annotations::NamedDefinition<'db>> {
    let parse = parse(db, file);
    let root = parse.syntax_node();
    let mut definitions: Vec<annotations::NamedDefinition<'db>> = Vec::new();
    let mut inline_enabled = None;
    for node in root.children() {
        match node.kind() {
            SyntaxKind::ANNOTATION => {
                if let Some(annotation) = comment_annotation(db, file, &node) {
                    definitions.extend(annotation.definitions.iter().cloned());
                }
            }
            SyntaxKind::TYPE_DEFINITION => {
                let enabled = *inline_enabled.get_or_insert_with(|| inline_annotations_enabled(db));
                let paired = paired_comment_definition(&node).is_some();
                for mut definition in annotations::lower_inline_annotation(db, &node).definitions {
                    if paired {
                        // One definition written two ways: on, the inline one wins; off, the
                        // comment applies alone.
                        if !enabled {
                            continue;
                        }
                        definitions.retain(|known| known.name != definition.name);
                    } else if !enabled {
                        // Off, an inline definition types nothing, but its name stays declared
                        // so uses of it are not also reported as unknown types.
                        definition.body = types::unknown(db);
                    }
                    definitions.push(definition);
                }
            }
            _ => {}
        }
    }
    for opaque in definitions
        .iter_mut()
        .filter_map(|definition| definition.opaque.as_mut())
    {
        opaque.home = Some(file);
    }
    definitions
}

#[salsa::tracked(returns(ref))]
pub fn project_type_definitions<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
) -> FxHashMap<types::Name<'db>, annotations::NamedDefinition<'db>> {
    let mut definitions = FxHashMap::default();
    for &file in files.files(db) {
        if *file.kind(db) != DocumentKind::Package {
            continue;
        }
        for definition in file_type_definitions(db, file) {
            definitions.insert(definition.name, definition.clone());
        }
    }
    definitions
}

/// Whether any package file binds `name` at top level, including the inner targets of
/// `a <- b <- value` and conditional writes.
pub fn package_binds(db: &dyn Db, files: ProjectFiles, name: &str) -> bool {
    let name = Symbol::new(name);
    package_definitions(db, files).contains_key(&name)
        || conditional_slot_items(db, files).contains_key(&name)
}

/// Every name a project file of any kind declares at top level: its named definitions and its
/// other top-level writes. Editor requests consult it before treating a name as a stub's, and it
/// folds the per-file memos the cold check already derives, so a lookup is one hash probe.
#[salsa::tracked(returns(ref))]
pub fn project_global_names(db: &dyn Db, files: ProjectFiles) -> FxHashSet<Symbol> {
    let mut names = FxHashSet::default();
    for &file in files.files(db) {
        names.extend(file_definitions(db, file).iter().map(|&(name, _)| name));
        names.extend(
            file_conditional_writers(db, file)
                .iter()
                .map(|&(name, _)| name),
        );
    }
    names
}

/// Items writing a top-level name other than their own (conditionally, or nested as in
/// `y <- (x <- 1L)`); cross-item reads with no unconditional winner join their types.
#[salsa::tracked(returns(ref))]
pub fn conditional_slot_items<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
) -> FxHashMap<Symbol, Vec<Item<'db>>> {
    conditional_writers_of(db, files, DocumentKind::Package)
}

/// The helper files' counterpart of [`conditional_slot_items`].
#[salsa::tracked(returns(ref))]
pub fn test_conditional_slot_items<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
) -> FxHashMap<Symbol, Vec<Item<'db>>> {
    conditional_writers_of(db, files, DocumentKind::TestHelper)
}

fn conditional_writers_of<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    kind: DocumentKind,
) -> FxHashMap<Symbol, Vec<Item<'db>>> {
    let mut writers: FxHashMap<Symbol, Vec<Item<'db>>> = FxHashMap::default();
    for &file in files.files(db) {
        if *file.kind(db) != kind {
            continue;
        }
        for &(name, item) in file_conditional_writers(db, file) {
            writers.entry(name).or_default().push(item);
        }
    }
    writers
}

/// The file's share of [`conditional_slot_items`]. The project-wide walks fold these per-file
/// memos rather than reading per-item ones: after an edit, salsa then verifies one memo per
/// untouched file by durability instead of one edge per item in the project.
///
/// Every package file is asked on the first check, so the items that cannot write a name other
/// than their own are screened on the file's tree here instead of each through per-item
/// queries. Reading the tree re-runs this on any edit to the file, which costs one walk of it,
/// and the value still backdates when the writers stay the same.
#[salsa::tracked(returns(ref))]
pub fn file_conditional_writers<'db>(
    db: &'db dyn Db,
    file: SourceFile,
) -> Vec<(Symbol, Item<'db>)> {
    let root = parse(db, file).syntax_node();
    let mut writers = Vec::new();
    for span in item_spans(db, file) {
        let node = root
            .child_or_token_at_range(span.range)
            .and_then(|element| element.into_node())
            .filter(|node| node.text_range() == span.range);
        if node.is_some_and(|node| binds_only_own_name(db, span.item, &node)) {
            continue;
        }
        writers.extend(
            item_side_names(db, span.item)
                .into_iter()
                .map(|name| (name, span.item)),
        );
    }
    writers
}

/// The top-level names an item binds besides its own, such as the bindings a branch or a loop
/// leaves behind.
fn item_side_names<'db>(db: &'db dyn Db, item: Item<'db>) -> Vec<Symbol> {
    let own_name = item.name(db);
    item_top_level_names(db, item)
        .filter(|name| own_name != Some(*name))
        .collect()
}

/// A per-name projection of the project-wide maps, so a check depends only on the names
/// it reads. `conditional_writers` serve the name when there is no winner.
#[derive(Debug, Clone, PartialEq, Eq, Default, salsa::SalsaValue)]
pub struct PackageName<'db> {
    pub winner: Option<Item<'db>>,
    pub conditional_writers: Vec<Item<'db>>,
}

#[salsa::tracked(returns(ref))]
pub fn package_name<'db>(db: &'db dyn Db, name: types::QueryName<'db>) -> PackageName<'db> {
    let Some(files) = ProjectFiles::try_get(db) else {
        return PackageName::default();
    };
    let text = name.name(db).symbol();
    PackageName {
        winner: package_definitions(db, files).get(&text).copied(),
        conditional_writers: conditional_slot_items(db, files)
            .get(&text)
            .cloned()
            .unwrap_or_default(),
    }
}

/// The project's files, one bit per file id. It reads the file list alone, so a reader does not
/// depend on what any file binds.
#[salsa::tracked(returns(ref))]
fn project_file_set(db: &dyn Db, files: ProjectFiles) -> Box<[u64]> {
    let mut members: Vec<u64> = Vec::new();
    for &file in files.files(db) {
        set_bit(&mut members, file.as_id().index() as usize);
    }
    members.into_boxed_slice()
}

fn bit(words: &[u64], index: usize) -> bool {
    words
        .get(index / 64)
        .is_some_and(|word| word & (1 << (index % 64)) != 0)
}

fn set_bit(words: &mut Vec<u64>, index: usize) {
    if index / 64 >= words.len() {
        words.resize(index / 64 + 1, 0);
    }
    words[index / 64] |= 1 << (index % 64);
}

/// One namespace layer's binding of a name, borrowed from wherever it was looked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NameLayer<'a, 'db> {
    pub winner: Option<Item<'db>>,
    pub conditional_writers: &'a [Item<'db>],
}

impl NameLayer<'_, '_> {
    pub fn binds(self) -> bool {
        self.winner.is_some() || !self.conditional_writers.is_empty()
    }
}

/// The package namespace's binding of `name`, or with `test` set, the helper files', through
/// the name's own projection, so a reader depends on that one name. Nothing binds a name when
/// there is no project. A check reads the names its item spells from [`item_links`] instead.
pub fn name_layer<'db>(db: &'db dyn Db, name: Symbol, test: bool) -> NameLayer<'db, 'db> {
    let name = types::QueryName::new(db, types::Name::new(db, name));
    let projection = match test {
        true => test_name(db, name),
        false => package_name(db, name),
    };
    NameLayer {
        winner: projection.winner,
        conditional_writers: &projection.conditional_writers,
    }
}

/// The test files' counterpart of [`package_name`].
#[salsa::tracked(returns(ref))]
pub fn test_name<'db>(db: &'db dyn Db, name: types::QueryName<'db>) -> PackageName<'db> {
    let Some(files) = ProjectFiles::try_get(db) else {
        return PackageName::default();
    };
    let text = name.name(db).symbol();
    PackageName {
        winner: test_definitions(db, files).get(&text).copied(),
        conditional_writers: test_conditional_slot_items(db, files)
            .get(&text)
            .cloned()
            .unwrap_or_default(),
    }
}

/// Tracked so readers cut off when the binding's scheme is unchanged. Cycles arise when a
/// statement reads its own conditionally-written name (`while (b > 0L) b <- b - 1L`).
#[salsa::tracked(
    returns(clone),
    cycle_fn = statement_binding_recover,
    cycle_initial = statement_binding_initial
)]
pub fn statement_binding_scheme<'db>(
    db: &'db dyn Db,
    item: Item<'db>,
    name: types::Name<'db>,
) -> Option<types::TypeScheme<'db>> {
    let check = item_check(db, item)?;
    let name = name.text(db);
    check
        .top_level_bindings
        .iter()
        .find(|(binding, _)| binding == name)
        .map(|(_, scheme)| scheme.clone())
}

fn statement_binding_initial<'db>(
    db: &'db dyn Db,
    _id: salsa::Id,
    _item: Item<'db>,
    _name: types::Name<'db>,
) -> Option<types::TypeScheme<'db>> {
    Some(types::TypeScheme::monomorphic(types::unknown(db)))
}

fn statement_binding_recover<'db>(
    db: &'db dyn Db,
    cycle: &salsa::Cycle,
    last_provisional: &Option<types::TypeScheme<'db>>,
    value: Option<types::TypeScheme<'db>>,
    _item: Item<'db>,
    _name: types::Name<'db>,
) -> Option<types::TypeScheme<'db>> {
    if &value == last_provisional {
        return value;
    }
    if cycle.iteration() >= SCHEME_ROUND_CAP {
        return Some(types::TypeScheme::monomorphic(types::unknown(db)));
    }
    value
}

/// The last top-level definition of each name across the package files.
pub fn package_definitions<'db>(db: &'db dyn Db, files: ProjectFiles) -> Definitions<'db> {
    Definitions {
        db,
        layer: definition_layer(db, files, false),
    }
}

/// The last top-level definition of each name across the helper files, which testthat
/// sources into the one environment every test file runs in.
pub fn test_definitions<'db>(db: &'db dyn Db, files: ProjectFiles) -> Definitions<'db> {
    Definitions {
        db,
        layer: definition_layer(db, files, true),
    }
}

/// One layer's top-level definitions, read through its chunks. A lookup of a name that no
/// file of the layer defines probes no chunk, and one of a defined name starts at the chunk
/// that wins it.
#[derive(Clone, Copy)]
pub struct Definitions<'db> {
    db: &'db dyn Db,
    layer: &'db DefinitionLayer<'db>,
}

impl<'db> Definitions<'db> {
    pub fn get(&self, name: &Symbol) -> Option<&'db Item<'db>> {
        let last = self.layer.last_chunk(*name);
        self.layer.chunks[..last]
            .iter()
            .rev()
            .find_map(|&chunk| definition_chunk(self.db, chunk).winners.get(name))
    }

    pub fn contains_key(&self, name: &Symbol) -> bool {
        self.get(name).is_some()
    }

    /// Every defined name, once per chunk that defines it.
    pub fn keys(self) -> impl Iterator<Item = &'db Symbol> + 'db {
        let db = self.db;
        self.layer
            .chunks
            .iter()
            .flat_map(move |&chunk| definition_chunk(db, chunk).winners.keys())
    }

    /// Every file that defines `name`, one entry per definition, in project order.
    pub fn defining_files(&self, name: Symbol) -> SmallVec<[SourceFile; 2]> {
        let last = self.layer.last_chunk(name);
        let mut files = SmallVec::new();
        for &chunk in &self.layer.chunks[..last] {
            let definitions = definition_chunk(self.db, chunk);
            match definitions.repeated.get(&name) {
                Some(repeated) => files.extend(repeated.iter().copied()),
                None => files.extend(
                    definitions
                        .winners
                        .get(&name)
                        .map(|item| *item.file(self.db)),
                ),
            }
        }
        files
    }
}

/// Files per definition chunk. A new top-level name re-folds its own chunk alone, and a lookup
/// probes at most one chunk per this many files.
const DEFINITION_CHUNK_FILES: usize = 32;

/// A run of a layer's files, in project order, whose definitions fold together.
#[salsa::interned(debug)]
pub struct DefinitionChunk<'db> {
    #[returns(ref)]
    pub files: Box<[SourceFile]>,
}

/// A layer's chunks and, per hash bucket of names, one more than the index of the last chunk
/// that defines a name in the bucket (0 when none does). Building it reads each chunk's names
/// once and inserts nothing into a map, which is what a new name costs on every keystroke
/// until it is complete.
#[derive(Debug, Clone, PartialEq, Eq, Default, salsa::SalsaValue)]
pub struct DefinitionLayer<'db> {
    chunks: Vec<DefinitionChunk<'db>>,
    last_chunk: Box<[u32]>,
}

impl DefinitionLayer<'_> {
    fn bucket(&self, name: Symbol) -> usize {
        let shift = u32::BITS - self.last_chunk.len().trailing_zeros();
        (name.index().wrapping_mul(0x9E37_79B9) >> shift) as usize
    }

    fn last_chunk(&self, name: Symbol) -> usize {
        match self.last_chunk.is_empty() {
            true => 0,
            false => self.last_chunk[self.bucket(name)] as usize,
        }
    }
}

#[salsa::tracked(returns(ref))]
fn definition_layer<'db>(db: &'db dyn Db, files: ProjectFiles, test: bool) -> DefinitionLayer<'db> {
    let kind = match test {
        true => DocumentKind::TestHelper,
        false => DocumentKind::Package,
    };
    let members: Vec<SourceFile> = files
        .files(db)
        .iter()
        .copied()
        .filter(|file| *file.kind(db) == kind)
        .collect();
    let chunks: Vec<DefinitionChunk<'db>> = members
        .chunks(DEFINITION_CHUNK_FILES)
        .map(|run| DefinitionChunk::new(db, Box::<[SourceFile]>::from(run)))
        .collect();
    let names: usize = chunks
        .iter()
        .map(|&chunk| definition_chunk(db, chunk).winners.len())
        .sum();
    if names == 0 {
        return DefinitionLayer {
            chunks,
            last_chunk: Box::default(),
        };
    }
    // Twice as many buckets as names keeps most lookups of an undefined name at one probe.
    let buckets = (names * 2).next_power_of_two().max(64);
    let mut layer = DefinitionLayer {
        chunks,
        last_chunk: vec![0; buckets].into_boxed_slice(),
    };
    for (index, &chunk) in layer.chunks.iter().enumerate() {
        let Ok(bound) = u32::try_from(index + 1) else {
            panic!("definition_layer: more chunks than u32::MAX");
        };
        for &name in definition_chunk(db, chunk).winners.keys() {
            let bucket = layer.bucket(name);
            layer.last_chunk[bucket] = bound;
        }
    }
    layer
}

/// One chunk's definitions: the last one of each name, and every defining file of the names
/// the chunk defines more than once.
#[derive(Debug, Clone, PartialEq, Eq, Default, salsa::SalsaValue)]
pub struct ChunkDefinitions<'db> {
    pub winners: FxHashMap<Symbol, Item<'db>>,
    /// One entry per definition, in project order; near-empty in a healthy project.
    pub repeated: FxHashMap<Symbol, Vec<SourceFile>>,
}

#[salsa::tracked(returns(ref))]
fn definition_chunk<'db>(db: &'db dyn Db, chunk: DefinitionChunk<'db>) -> ChunkDefinitions<'db> {
    let mut definitions = ChunkDefinitions::default();
    for &file in chunk.files(db).iter() {
        let own = file_definitions(db, file);
        definitions.winners.reserve(own.len());
        for &(name, item) in own {
            if let Some(previous) = definitions.winners.insert(name, item) {
                definitions
                    .repeated
                    .entry(name)
                    .or_insert_with(|| vec![*previous.file(db)])
                    .push(file);
            }
        }
    }
    definitions
}

/// The names `file` defines that the package defines more than once, each with every
/// defining file in project order. Per file, so a new name elsewhere costs each reading file
/// one probe per name it defines, and the value backdates while nothing duplicates.
#[salsa::tracked(returns(ref))]
pub fn file_duplicate_definitions(
    db: &dyn Db,
    file: SourceFile,
) -> Vec<(Symbol, SmallVec<[SourceFile; 2]>)> {
    let Some(files) = ProjectFiles::try_get(db) else {
        return Vec::new();
    };
    let definitions = package_definitions(db, files);
    let mut duplicated: Vec<(Symbol, SmallVec<[SourceFile; 2]>)> = Vec::new();
    for &(name, _) in file_definitions(db, file) {
        if duplicated.iter().any(|(seen, _)| *seen == name) {
            continue;
        }
        let defining = definitions.defining_files(name);
        if defining.len() > 1 {
            duplicated.push((name, defining));
        }
    }
    duplicated
}

/// The file's named function and value items in item order, the candidates for
/// [`package_definitions`]. Per file for the same reason as [`file_conditional_writers`].
/// Names are symbols so the project-wide folds hash and copy four bytes per name, which is
/// what a new top-level binding costs on every keystroke until it is named.
#[salsa::tracked(returns(ref))]
pub fn file_definitions<'db>(db: &'db dyn Db, file: SourceFile) -> Vec<(Symbol, Item<'db>)> {
    item_tree(db, file)
        .iter()
        .filter(|item| matches!(*item.kind(db), ItemKind::Function | ItemKind::Value))
        .filter_map(|&item| Some((item.name(db)?, item)))
        .collect()
}

/// `generic.class` split at the last dot (`as.character.myclass`), the generic being
/// stub-declared or in `generics`. Dispatch is invisible to the checker, so this keeps
/// methods and their mandated formals from looking unused.
pub fn is_s3_method_name(db: &dyn Db, name: &str, generics: &FxHashSet<String>) -> bool {
    let Some((generic, class)) = name.rsplit_once('.') else {
        return false;
    };
    if generic.is_empty() || class.is_empty() {
        return false;
    }
    generics.contains(generic)
        || crate::stubs::stubs(db).is_some_and(|library| {
            library.schemes.contains_key(generic)
                || library
                    .exports_by_namespace
                    .values()
                    .any(|exports| exports.contains(generic))
        })
}

pub fn s3_generics(db: &dyn Db, file: SourceFile) -> FxHashSet<String> {
    let mut generics = file_s3_generics(db, file).clone();
    if let Some(files) = ProjectFiles::try_get(db) {
        for &other in files.files(db) {
            if other != file && *other.kind(db) == DocumentKind::Package {
                generics.extend(file_s3_generics(db, other).iter().cloned());
            }
        }
    }
    generics
}

/// The `UseMethod` argument is ignored: a mismatch is a runtime error R reports itself.
#[salsa::tracked(returns(ref))]
pub(crate) fn file_s3_generics(db: &dyn Db, file: SourceFile) -> FxHashSet<String> {
    let mut generics = FxHashSet::default();
    for &item in item_tree(db, file) {
        if let Some(name) = item.name(db)
            && *reads_use_method(db, item)
        {
            generics.insert(name.as_str().to_owned());
        }
    }
    generics
}

/// A firewall, so a body edit does not re-derive the file's generics.
#[salsa::tracked]
pub(crate) fn reads_use_method<'db>(db: &'db dyn Db, item: Item<'db>) -> bool {
    item_naming(db, item)
        .as_ref()
        .is_some_and(|naming| naming.non_locals.values().any(|name| *name == "UseMethod"))
}

fn push_unique<T: PartialEq>(items: &mut Vec<T>, item: T) {
    if !items.contains(&item) {
        items.push(item);
    }
}

/// Where a read past the item's own scope takes its scheme from, nearest first.
#[derive(Clone, Copy)]
enum Source<'a, 'db> {
    /// A definition of the name: its scheme always answers, which ends the search.
    Definition(Item<'db>),
    /// A statement that binds the name on the side, which answers only when its check
    /// writes the name.
    Statement(Item<'db>),
    /// The writers of a name no definition binds, which answer when any of them writes it.
    Conditional(&'a [Item<'db>]),
}

fn binder_source<'a, 'db>(db: &'db dyn Db, binder: Item<'db>, name: &str) -> Source<'a, 'db> {
    match binder.name(db).is_some_and(|own| own.as_str() == name) {
        true => Source::Definition(binder),
        false => Source::Statement(binder),
    }
}

fn layer_source<'a, 'db>(
    winner: Option<Item<'db>>,
    conditional_writers: &'a [Item<'db>],
) -> Option<Source<'a, 'db>> {
    match winner {
        Some(winner) => Some(Source::Definition(winner)),
        None => {
            (!conditional_writers.is_empty()).then_some(Source::Conditional(conditional_writers))
        }
    }
}

/// The names an item binds at top level, each once and in no promised order. Most items bind
/// only their own name, which the item carries, so only the others keep a set.
pub fn item_top_level_names<'db>(
    db: &'db dyn Db,
    item: Item<'db>,
) -> impl Iterator<Item = Symbol> + 'db {
    let own_only = item_binds_only_own_name(db, item);
    let own = own_only.then(|| item.name(db)).flatten();
    let bound = (!own_only).then(|| item_bound_names(db, item));
    own.into_iter().chain(bound.into_iter().flatten().copied())
}

#[salsa::tracked(returns(ref))]
fn item_bound_names<'db>(db: &'db dyn Db, item: Item<'db>) -> SortedSet<Symbol> {
    let Some(naming) = item_naming(db, item) else {
        return SortedSet::default();
    };
    naming
        .bindings
        .iter()
        .filter(|(slot, binding)| {
            binding.kind == naming::BindingKind::TopLevel
                || naming.extras().loop_bound_slots.contains(*slot)
        })
        .map(|(_, binding)| binding.name)
        .collect()
}

/// The items an item's check can read exports from: the binders in its own file, and for the
/// names it reads past its file, the sourced definition and the helper and package layers in
/// the order `SalsaGlobals` resolves them. Every read `SalsaGlobals` can make for a name the
/// item spells is here, so a cycle through them never closes inside salsa. They are part of the
/// item's [`item_links`], which a body edit that only shifts ranges backdates, so the walks
/// that find cyclic groups do not re-run for it.
pub fn item_interface_edges<'db>(db: &'db dyn Db, item: Item<'db>) -> &'db [Item<'db>] {
    item_links(db, item).edges()
}

fn interface_edges<'db>(
    db: &'db dyn Db,
    item: Item<'db>,
    naming: &naming::ItemNaming,
    links: &ItemLinks<'db>,
    names: &[Symbol],
) -> Vec<Item<'db>> {
    let package = *item.file(db).kind(db) == DocumentKind::Package;
    // How the item reads each listed name, as bits at the name's position in its links: through
    // its file's frame first (immediately or deferred), straight from the layers
    // (`enclosing_scheme`, and `namespace_scheme` outside a package file), or as a side binding.
    const IMMEDIATE: u8 = 1;
    const DEFERRED: u8 = 2;
    const LAYERS: u8 = 4;
    const SIDE: u8 = 8;
    let through_frame = |deferred: bool| if deferred { DEFERRED } else { IMMEDIATE };
    let past_file = if package { 0 } else { LAYERS };
    let mut reads = vec![0_u8; names.len()];
    let mut mark = |name: Symbol, how: u8| {
        if let Some(read) = links
            .position(name)
            .and_then(|position| reads.get_mut(position))
        {
            *read |= how;
        }
    };
    for (id, &name) in naming.non_locals.iter() {
        mark(
            name,
            through_frame(naming.deferred_non_locals.contains(id)) | past_file,
        );
    }
    for (id, &name) in naming.quiet_reads.iter() {
        mark(
            name,
            through_frame(naming.extras().deferred_quiet_reads.contains(id)),
        );
    }
    for name in naming.namespace_reads.values().filter_map(|read| read.name) {
        mark(name, if package { IMMEDIATE } else { LAYERS });
    }
    let top_level = |slot: &naming::BindingId| {
        naming
            .bindings
            .get(slot)
            .is_some_and(|binding| binding.kind == naming::BindingKind::TopLevel)
    };
    for (callee, fallback) in naming.callee_fallbacks.iter() {
        let Some(slot) = naming.resolutions.get(callee) else {
            continue;
        };
        let Some(binding) = naming.bindings.get(slot) else {
            continue;
        };
        match top_level(slot) || fallback.outer.iter().any(top_level) {
            true => mark(binding.name, past_file),
            false => mark(binding.name, through_frame(fallback.deferred)),
        }
    }
    // A top-level slot read before the item writes it reads the binding that stood before
    // the item.
    for &name in naming.used_top_level_names.iter() {
        mark(name, IMMEDIATE);
    }
    for name in item_side_names(db, item) {
        mark(name, SIDE);
    }
    let mut targets: Vec<Item<'db>> = Vec::new();
    for (position, (&name, &how)) in names.iter().zip(&reads).enumerate() {
        if how == 0 {
            continue;
        }
        let mut layered = how & LAYERS != 0;
        let mut earlier = false;
        // A side binding a branch or loop may leave unwritten reads the earlier binding.
        if how & SIDE != 0 {
            match links.bindings(position, false).frame {
                Some(binder) => push_unique(&mut targets, binder),
                None => earlier = true,
            }
        }
        for deferred in [false, true] {
            if how & through_frame(deferred) == 0 {
                continue;
            }
            let binder = links.bindings(position, deferred).frame;
            match binder.map(|binder| binder_source(db, binder, name.as_str())) {
                Some(Source::Definition(binder)) => push_unique(&mut targets, binder),
                Some(Source::Statement(binder)) => {
                    push_unique(&mut targets, binder);
                    layered = true;
                }
                Some(Source::Conditional(_)) | None => layered = true,
            }
        }
        let bindings = links.bindings(position, false);
        if layered {
            for layer in bindings.layers() {
                match layer_source(layer.winner, layer.conditional_writers) {
                    Some(Source::Definition(item) | Source::Statement(item)) => {
                        push_unique(&mut targets, item);
                        break;
                    }
                    Some(Source::Conditional(writers))
                        if writers.len() > CONDITIONAL_SLOT_JOIN_CAP =>
                    {
                        break;
                    }
                    Some(Source::Conditional(writers)) => {
                        for &writer in writers {
                            push_unique(&mut targets, writer);
                        }
                    }
                    None => {}
                }
            }
        }
        if earlier && let Some(winner) = bindings.layers().find_map(|layer| layer.winner) {
            push_unique(&mut targets, winner);
        }
    }
    // The walk above follows the names in the order they were interned, which parallel
    // workers change from run to run, and so does an item's id. An item's file, spelling,
    // kind and disambiguator do not, and together they identify it.
    targets.sort_unstable_by_key(|target| {
        (
            target.file(db).as_id().index(),
            target.name(db),
            *target.kind(db) as u8,
            *target.disambiguator(db),
        )
    });
    targets
}

/// Where the project binds each name an item's naming lists, outside the item's own scopes:
/// the binders in the item's file, a sourced file's definition, and the helper and package
/// namespaces. One query per item resolves them all, so a check reads its globals from one
/// array. It is the item's projection of the project-wide name maps: a new top-level name
/// anywhere re-runs it, and it backdates unless one of the item's own names moved, so the
/// item's check and edges depend on exactly the names the item reads.
///
/// The layout is one word per name and one word and one item per binding. Every item keeps
/// its links for the whole run, most names have one binding or none, and a row of five
/// optional items per name would cost four times the memory. Two thin vectors hold it all, so
/// the memo is two pointers wide and an item without links allocates nothing.
#[derive(Debug, Clone, PartialEq, Eq, Default, salsa::SalsaValue)]
pub struct ItemLinks<'db> {
    /// A header, the listed names, then the bindings. The header is the number of names
    /// above [`FILE_IN_PROJECT`]. A name is its symbol's index, and the names are sorted. A
    /// binding is the position of its name above its [`LinkKind`], and the bindings are
    /// sorted, so a name's bindings are adjacent and so are the conditional writers of one
    /// layer. Symbols are numbered in the order they were interned, which differs between
    /// runs, so the names are only ever searched, never walked for a result.
    words: ThinVec<u32>,
    /// Per binding, the item it names, then [`item_interface_edges`] in an order that is the
    /// same on every run.
    items: ThinVec<Item<'db>>,
}

/// The header bit that says the item's file is one of the project's, so that the package
/// layer holds every top-level name a package file binds, and the helper layer every one a
/// helper file binds.
const FILE_IN_PROJECT: u32 = 1;
const LINK_KIND_BITS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkKind {
    /// The binder in the item's file an immediate read sees ([`FrameBinders::binder`]).
    Immediate,
    /// The binder in the item's file a deferred read sees.
    Deferred,
    /// The definition in a file the item's file sources.
    Sourced,
    TestWinner,
    TestWriter,
    PackageWinner,
    PackageWriter,
}

/// What a read of one name sees outside the reading item, nearest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct NameBindings<'a, 'db> {
    /// The binder in the reader's own file.
    frame: Option<Item<'db>>,
    sourced: Option<Item<'db>>,
    test: NameLayer<'a, 'db>,
    package: NameLayer<'a, 'db>,
}

#[salsa::tracked(returns(ref))]
fn item_links<'db>(db: &'db dyn Db, item: Item<'db>) -> ItemLinks<'db> {
    let Some(naming) = item_naming(db, item) else {
        return ItemLinks::default();
    };
    let mut names: Vec<Symbol> = naming
        .non_locals
        .values()
        .chain(naming.quiet_reads.values())
        .chain(naming.extras().quiet_operator_reads.iter())
        .chain(naming.used_top_level_names.iter())
        .copied()
        .chain(naming.namespace_reads.values().filter_map(|read| read.name))
        .chain(naming.callee_fallbacks.iter().filter_map(|(callee, _)| {
            let slot = naming.resolutions.get(callee)?;
            Some(naming.bindings.get(slot)?.name)
        }))
        .chain(item_side_names(db, item))
        .collect();
    names.sort_unstable_by_key(|name| name.index());
    names.dedup();
    let file = *item.file(db);
    let kind = *file.kind(db);
    let frame = FrameBinders::of(db, item);
    let sources_files = !sourced_files(db, file).is_empty();
    let project = ProjectFiles::try_get(db);
    let test = project
        .filter(|_| matches!(kind, DocumentKind::Test | DocumentKind::TestHelper))
        .map(|files| {
            (
                test_definitions(db, files),
                test_conditional_slot_items(db, files),
            )
        });
    let package = project.map(|files| {
        (
            package_definitions(db, files),
            conditional_slot_items(db, files),
        )
    });
    let Ok(name_count) = u32::try_from(names.len()) else {
        panic!("item_links: an item lists more than u32::MAX names");
    };
    assert!(
        name_count < 1 << (u32::BITS - LINK_KIND_BITS),
        "item_links: an item lists more names than a binding can address"
    );
    let file_in_project = project
        .is_some_and(|files| bit(project_file_set(db, files), file.as_id().index() as usize));
    let mut words: Vec<u32> = Vec::with_capacity(1 + 2 * names.len());
    words.push(name_count << 1 | if file_in_project { FILE_IN_PROJECT } else { 0 });
    words.extend(names.iter().map(|name| name.index()));
    let mut items: Vec<Item<'db>> = Vec::with_capacity(names.len());
    for (position, &name) in (0_u32..).zip(&names) {
        let mut link = |kind: LinkKind, item: Item<'db>| {
            words.push(position << LINK_KIND_BITS | kind as u32);
            items.push(item);
        };
        if let Some(binder) = frame.binder(name, false) {
            link(LinkKind::Immediate, binder);
        }
        // A deferred read in a package file sees the project-wide winner, never the file's.
        if kind != DocumentKind::Package
            && let Some(binder) = frame.binder(name, true)
        {
            link(LinkKind::Deferred, binder);
        }
        if sources_files && let Some(definition) = *sourced_name_definition(db, file, name) {
            link(LinkKind::Sourced, definition);
        }
        for (layer, winner_kind, writer_kind) in [
            (test, LinkKind::TestWinner, LinkKind::TestWriter),
            (package, LinkKind::PackageWinner, LinkKind::PackageWriter),
        ] {
            let Some((winners, writers)) = layer else {
                continue;
            };
            // The writers serve a name only when no definition wins it, and past the join cap
            // only their count is read, so a run keeps at most one more than the cap.
            match winners.get(&name) {
                Some(&winner) => link(winner_kind, winner),
                None => {
                    for &writer in writers
                        .get(&name)
                        .into_iter()
                        .flatten()
                        .take(CONDITIONAL_SLOT_JOIN_CAP + 1)
                    {
                        link(writer_kind, writer);
                    }
                }
            }
        }
    }
    let mut links = ItemLinks {
        words: ThinVec::from(words),
        items: ThinVec::from(items),
    };
    let edges = interface_edges(db, item, naming, &links, &names);
    // The edges go behind the bindings in a vector sized for both: growing it in place would
    // round the allocation up to the next doubling.
    let mut items = ThinVec::with_capacity(links.items.len() + edges.len());
    items.extend(links.items.iter().copied().chain(edges));
    links.items = items;
    links
}

impl<'db> ItemLinks<'db> {
    fn name_count(&self) -> usize {
        self.words
            .first()
            .map_or(0, |&header| (header >> 1) as usize)
    }

    fn file_in_project(&self) -> bool {
        self.words
            .first()
            .is_some_and(|&header| header & FILE_IN_PROJECT != 0)
    }

    /// The bindings' words, which follow the header and the names.
    fn binding_words(&self) -> &[u32] {
        self.words.get(1 + self.name_count()..).unwrap_or_default()
    }

    fn edges(&self) -> &[Item<'db>] {
        self.items
            .get(self.binding_words().len()..)
            .unwrap_or_default()
    }

    fn position(&self, name: Symbol) -> Option<usize> {
        self.words
            .get(1..1 + self.name_count())?
            .binary_search(&name.index())
            .ok()
    }

    /// What a read of the name at `position` sees, immediately or deferred.
    fn bindings(&self, position: usize, deferred: bool) -> NameBindings<'_, 'db> {
        let words = self.binding_words();
        let of_name = |word: u32| (word >> LINK_KIND_BITS) as usize;
        let mut bindings = NameBindings::default();
        let mut index = words.partition_point(|&word| of_name(word) < position);
        while let Some(&word) = words.get(index)
            && of_name(word) == position
        {
            // The writers of one layer share a word, so a run of equal words is one list.
            let run = words[index..]
                .iter()
                .take_while(|&&other| other == word)
                .count();
            let items = self.items.get(index..index + run).unwrap_or_default();
            let first = items.first().copied();
            match word & ((1 << LINK_KIND_BITS) - 1) {
                kind if kind == LinkKind::Immediate as u32 => {
                    if !deferred {
                        bindings.frame = first;
                    }
                }
                kind if kind == LinkKind::Deferred as u32 => {
                    if deferred {
                        bindings.frame = first;
                    }
                }
                kind if kind == LinkKind::Sourced as u32 => bindings.sourced = first,
                kind if kind == LinkKind::TestWinner as u32 => bindings.test.winner = first,
                kind if kind == LinkKind::TestWriter as u32 => {
                    bindings.test.conditional_writers = items;
                }
                kind if kind == LinkKind::PackageWinner as u32 => bindings.package.winner = first,
                _ => bindings.package.conditional_writers = items,
            }
            index += run;
        }
        bindings
    }
}

impl<'a, 'db> NameBindings<'a, 'db> {
    /// The namespaces a read searches past the reader's own file, nearest first: a sourced
    /// file's definition, then the helpers' bindings, which a test or helper file sees before
    /// the package namespace.
    fn layers(self) -> impl Iterator<Item = NameLayer<'a, 'db>> {
        let sourced = NameLayer {
            winner: self.sourced,
            conditional_writers: &[],
        };
        [sourced, self.test, self.package].into_iter()
    }

    /// Whether every read resolves the same through both: a layer's writers count only when
    /// it has no winner, and past the join cap only as that many.
    fn reads_like(self, other: NameBindings<'_, 'db>) -> bool {
        fn source<'a, 'db>(layer: NameLayer<'a, 'db>) -> (Option<Item<'db>>, &'a [Item<'db>]) {
            match layer.winner {
                Some(winner) => (Some(winner), &[]),
                None => {
                    let writers = layer.conditional_writers;
                    let kept = writers.len().min(CONDITIONAL_SLOT_JOIN_CAP + 1);
                    (None, &writers[..kept])
                }
            }
        }
        self.frame == other.frame && self.layers().map(source).eq(other.layers().map(source))
    }
}

/// Facts read off an item's own syntax that passes need after a diagnostics-only host has
/// dropped the file's tree. They share one memo because each is a `bool` that rarely changes, and a
/// memo per fact costs more to keep than the fact costs to compute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, salsa::SalsaValue)]
pub struct ItemSyntaxFlags {
    /// The item's top-level writes are at most its own binding, so the common case needs no
    /// naming pass.
    pub binds_only_own_name: bool,
    /// Its `#:` block carries `@pure`.
    pub comment_pure: bool,
    /// It binds a function marked `@pure function`, which counts only while inline
    /// annotations are enabled.
    pub inline_pure: bool,
    /// It may be a `body(name) <-` or `formals(name) <-` write, which replaces a function's
    /// code or parameter list. It may overcount; `file_code_rewrites` reads the item's HIR to
    /// confirm.
    pub rewrites_code: bool,
    /// It registers an arithmetic method through S7 or S4 (`S7::method(`+`, list(a, b)) <- f`,
    /// `setMethod("Arith", ...)`), which dispatches on a class no type declares.
    pub registers_arithmetic_method: bool,
}

#[salsa::tracked(returns(copy))]
pub fn item_syntax_flags<'db>(db: &'db dyn Db, item: Item<'db>) -> ItemSyntaxFlags {
    let comment_pure = item_annotation_syntax(db, item)
        .is_some_and(|syntax| annotations::declares_pure(&syntax.syntax_node()));
    let Some(syntax) = item_syntax(db, item) else {
        return ItemSyntaxFlags {
            comment_pure,
            ..ItemSyntaxFlags::default()
        };
    };
    let root = syntax.syntax_node();
    let inline_pure = root.kind() == SyntaxKind::BINARY_EXPR
        && root.children().any(|child| {
            child.kind() == SyntaxKind::FUNCTION_DEF
                && child
                    .children()
                    .any(|part| part.kind() == SyntaxKind::PURE_MARKER)
        });
    ItemSyntaxFlags {
        binds_only_own_name: binds_only_own_name(db, item, &root),
        comment_pure,
        inline_pure,
        rewrites_code: BinaryExpr::cast(root.clone()).is_some_and(|assignment| {
            [assignment.lhs(), assignment.rhs()]
                .into_iter()
                .flatten()
                .filter_map(|mut side| {
                    // `formals(f)[["x"]] <- v` and `formals(f)$x <- v` rewrite the list too.
                    while matches!(
                        side.kind(),
                        SyntaxKind::SUBSET_EXPR
                            | SyntaxKind::SUBSET2_EXPR
                            | SyntaxKind::DOLLAR_EXPR
                    ) {
                        side = side.first_child()?;
                    }
                    (side.kind() == SyntaxKind::CALL_EXPR).then_some(side)
                })
                .filter_map(|side| side.first_child())
                .any(|callee| {
                    matches!(
                        callee.text().to_string().as_str(),
                        "body" | "base::body" | "formals" | "base::formals"
                    )
                })
        }),
        registers_arithmetic_method: registers_arithmetic_method(&root),
    }
}

fn registers_arithmetic_method(root: &SyntaxNode) -> bool {
    // `S7::method(`+`, ...) <- f` names the generic in the call on the left;
    // `setMethod("+", ...)` is the whole statement.
    let call = match BinaryExpr::cast(root.clone()) {
        Some(assignment) => assignment.lhs(),
        None => Some(root.clone()),
    };
    let Some(call) = call.filter(|call| call.kind() == SyntaxKind::CALL_EXPR) else {
        return false;
    };
    let mut children = call.children();
    let Some(callee) = children.next() else {
        return false;
    };
    if !matches!(
        callee.text().to_string().as_str(),
        "method" | "S7::method" | "setMethod" | "methods::setMethod"
    ) {
        return false;
    }
    let Some(generic) = children
        .find(|child| child.kind() == SyntaxKind::ARGUMENT_LIST)
        .and_then(|arguments| arguments.children().next())
    else {
        return false;
    };
    let generic = generic.text().to_string();
    let generic = generic.trim().trim_matches(['`', '"', '\'']);
    check::arithmetic_method_prefixes().any(|prefix| prefix.strip_suffix('.') == Some(generic))
}

pub(crate) fn item_binds_only_own_name<'db>(db: &'db dyn Db, item: Item<'db>) -> bool {
    item_syntax_flags(db, item).binds_only_own_name
}

fn binds_only_own_name(db: &dyn Db, item: Item<'_>, node: &SyntaxNode) -> bool {
    // `name <- function(...)` binds only its own name at top level, since the body is a scope
    // of its own. Most items are functions, and skipping them keeps whole-project walks, such
    // as the loader's strict-mode classification, from naming everything.
    if *item.kind(db) == ItemKind::Function && node.kind() == SyntaxKind::BINARY_EXPR {
        return true;
    }
    // Only a write evaluated in the top-level frame binds a top-level name, so an item whose
    // text holds no write besides its own binds its own name alone. Most value and statement
    // items are of this shape (`x <- list(...)`, `library(pkg)`). A named item binds its name
    // with a token only when it is an assignment: `setGeneric("f", ...)` writes none.
    let own_write = item.name(db).is_some() && node.kind() == SyntaxKind::BINARY_EXPR;
    write_tokens(node) <= usize::from(own_write)
}

/// The tokens outside nested functions that can start a write in naming: an assignment
/// operator, `for`, a destructuring `%<-%` or `%->%`, and the by-reference `:=` called by
/// name, `setnames` and `setcolorder` (bare, backticked or as a string, since `':='(a, b)`
/// calls the same function), and `foreach`, whose iterator arguments bind loop variables in
/// the frame that runs the loop. It may overcount, which only costs a naming pass, but a write
/// naming records that this misses would drop a top-level binding.
fn write_tokens(node: &SyntaxNode) -> usize {
    node.node_ref()
        .tokens_outside(
            |kind| kind == SyntaxKind::FUNCTION_DEF,
            |kind| {
                matches!(
                    kind,
                    SyntaxKind::LESS_MINUS
                        | SyntaxKind::LESS2_MINUS
                        | SyntaxKind::MINUS_GREATER
                        | SyntaxKind::MINUS_GREATER2
                        | SyntaxKind::COLON_EQ
                        | SyntaxKind::FOR_KW
                        | SyntaxKind::EQ
                        | SyntaxKind::SPECIAL
                        | SyntaxKind::IDENT
                        | SyntaxKind::STRING
                )
            },
        )
        .filter(|token| match token.kind() {
            SyntaxKind::EQ => token.parent().map(NodeRef::kind) == Some(SyntaxKind::BINARY_EXPR),
            SyntaxKind::SPECIAL => matches!(token.text(), "%<-%" | "%->%"),
            SyntaxKind::IDENT | SyntaxKind::STRING => matches!(
                token.text().trim_matches(['`', '"', '\'']),
                ":=" | "setnames"
                    | "setcolorder"
                    | "set"
                    | "setattr"
                    | "setDT"
                    | "setDF"
                    | "foreach"
            ),
            _ => true,
        })
        .count()
}

/// Every other file whose items a check of `file` can read exports from, transitively through
/// the interface edges, in no particular order. A file's checked findings can change only
/// when its own text, one of these files, or the project's top-level declarations change.
pub fn file_dependency_files(db: &dyn Db, file: SourceFile) -> Vec<SourceFile> {
    let mut seen: FxHashSet<Item<'_>> = FxHashSet::default();
    let mut stack: Vec<Item<'_>> = item_tree(db, file).clone();
    let mut files: FxHashSet<SourceFile> = FxHashSet::default();
    while let Some(item) = stack.pop() {
        if !seen.insert(item) {
            continue;
        }
        let owner = *item.file(db);
        if owner != file {
            files.insert(owner);
        }
        stack.extend(item_interface_edges(db, item).iter().copied());
    }
    files.into_iter().collect()
}

/// The cyclic group an item belongs to, members in canonical order (project file order, then
/// item order), or `None` when no read cycle runs through the item. A group must resolve
/// through one canonical fixpoint, since iterating from whichever member was queried first
/// would make the round-cap pins depend on query order.
pub fn item_group<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    item: Item<'db>,
) -> Option<&'db [Item<'db>]> {
    let group = file_group(db, files, item);
    if syntax::testing::invariants_enabled() {
        assert_eq!(
            group.map(|members| members.iter().copied().collect::<FxHashSet<_>>()),
            item_group_from_scratch(db, item),
            "the file's cyclic groups disagree with the item's own reachability"
        );
    }
    group
}

fn file_group<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    item: Item<'db>,
) -> Option<&'db [Item<'db>]> {
    file_interface_groups(db, files, *item.file(db))
        .members
        .iter()
        .find(|members| members.contains(&item))
        .map(|members| &**members)
}

/// The members of the item's cyclic group from reachability alone: every item the item reaches
/// that reaches it back. It shares only the edges with [`file_interface_groups`], so it checks
/// the component walk as well as the per-file bookkeeping.
fn item_group_from_scratch<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<FxHashSet<Item<'db>>> {
    let mut reached: FxHashSet<Item<'db>> = FxHashSet::default();
    let mut readers: FxHashMap<Item<'db>, Vec<Item<'db>>> = FxHashMap::default();
    let mut expanded: FxHashSet<Item<'db>> = FxHashSet::from_iter([item]);
    let mut stack = vec![item];
    while let Some(reader) = stack.pop() {
        for &target in item_interface_edges(db, reader) {
            readers.entry(target).or_default().push(reader);
            reached.insert(target);
            if expanded.insert(target) {
                stack.push(target);
            }
        }
    }
    if !reached.contains(&item) {
        return None;
    }
    // Every reader recorded above is reachable from the item, so walking the reversed edges
    // from the item collects exactly the items on a cycle through it.
    let mut members: FxHashSet<Item<'db>> = FxHashSet::from_iter([item]);
    let mut stack = vec![item];
    while let Some(target) = stack.pop() {
        for &reader in readers.get(&target).into_iter().flatten() {
            if members.insert(reader) {
                stack.push(reader);
            }
        }
    }
    Some(members)
}

/// The cyclic groups the items of one file belong to, in the canonical order of their first
/// members. Most files have none. The value names items and no positions, so a check that reads
/// it is unaffected by an edit that moves the file's items without changing a cycle.
#[derive(Debug, Clone, PartialEq, Eq, Default, salsa::SalsaValue)]
pub struct FileGroups<'db> {
    members: Vec<Box<[Item<'db>]>>,
}

/// One walk per file finds the groups of all its items. It visits only what the file's items
/// can read, transitively, because a strongly connected component lies inside the reachable
/// set of each of its members. A check therefore depends on the edges its file can reach
/// rather than on every item in the project, and an edit re-walks only the files that reach
/// an edge it changed.
#[salsa::tracked(returns(ref))]
pub fn file_interface_groups<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    file: SourceFile,
) -> FileGroups<'db> {
    let mut order: Option<FxHashMap<SourceFile, usize>> = None;
    let mut keyed: Vec<(CanonicalPosition, Box<[Item<'db>]>)> = Vec::new();
    strongly_connected(db, item_tree(db, file).iter().copied(), |members| {
        if !members.iter().any(|member| *member.file(db) == file) || !cyclic(db, members) {
            return;
        }
        let order = order.get_or_insert_with(|| file_order(db, files));
        let group = canonical_order(db, order, members);
        let first = group
            .first()
            .map(|&member| canonical_position(db, order, member));
        keyed.push((first.unwrap_or_default(), group));
    });
    // Components arrive in discovery order, which a new item elsewhere in the file can change,
    // and sorting keeps the value equal across such an edit.
    keyed.sort_by_key(|&(first, _)| first);
    FileGroups {
        members: keyed.into_iter().map(|(_, group)| group).collect(),
    }
}

/// Tarjan's algorithm over the interface edges reachable from `roots`, reporting each strongly
/// connected component once, callees before callers. Iterative, because recursion depth would
/// scale with the longest read chain.
fn strongly_connected<'db>(
    db: &'db dyn Db,
    roots: impl IntoIterator<Item = Item<'db>>,
    mut component: impl FnMut(&[Item<'db>]),
) {
    let mut nodes: Vec<Item<'db>> = Vec::new();
    let mut index_of: FxHashMap<Item<'db>, usize> = FxHashMap::default();
    // A node's low link, or `OFF_STACK` once its component is reported.
    const OFF_STACK: usize = usize::MAX;
    let mut low: Vec<usize> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut work: Vec<(usize, &'db [Item<'db>], usize)> = Vec::new();
    let mut members: Vec<Item<'db>> = Vec::new();
    for root in roots {
        if index_of.contains_key(&root) {
            continue;
        }
        let mut discovered = Some(root);
        loop {
            if let Some(target) = discovered.take() {
                let target_index = nodes.len();
                nodes.push(target);
                index_of.insert(target, target_index);
                low.push(target_index);
                stack.push(target_index);
                work.push((target_index, item_interface_edges(db, target), 0));
            }
            let Some(&mut (node, edges, ref mut edge_cursor)) = work.last_mut() else {
                break;
            };
            if let Some(&target) = edges.get(*edge_cursor) {
                *edge_cursor += 1;
                match index_of.get(&target) {
                    Some(&target_index) => {
                        if low[target_index] != OFF_STACK {
                            low[node] = low[node].min(target_index);
                        }
                    }
                    None => discovered = Some(target),
                }
                continue;
            }
            work.pop();
            let node_low = low[node];
            if let Some(&(parent, _, _)) = work.last() {
                low[parent] = low[parent].min(node_low);
            }
            // Discovery order doubles as the Tarjan index, so a root is a node whose low link
            // is its own position.
            if node_low == node {
                members.clear();
                while let Some(member) = stack.pop() {
                    low[member] = OFF_STACK;
                    members.push(nodes[member]);
                    if member == node {
                        break;
                    }
                }
                component(&members);
            }
        }
    }
}

fn cyclic<'db>(db: &'db dyn Db, members: &[Item<'db>]) -> bool {
    match members {
        [item] => item_interface_edges(db, *item).contains(item),
        _ => true,
    }
}

fn file_order(db: &dyn Db, files: ProjectFiles) -> FxHashMap<SourceFile, usize> {
    files
        .files(db)
        .iter()
        .enumerate()
        .map(|(index, &file)| (file, index))
        .collect()
}

fn canonical_order<'db>(
    db: &'db dyn Db,
    file_order: &FxHashMap<SourceFile, usize>,
    members: &[Item<'db>],
) -> Box<[Item<'db>]> {
    let mut group = members.to_vec();
    group.sort_by_cached_key(|&member| canonical_position(db, file_order, member));
    group.into_boxed_slice()
}

/// Project file order, then item order, with an item outside the project first.
type CanonicalPosition = (Option<usize>, Option<usize>);

fn canonical_position<'db>(
    db: &'db dyn Db,
    file_order: &FxHashMap<SourceFile, usize>,
    member: Item<'db>,
) -> CanonicalPosition {
    let file = *member.file(db);
    let item_order = item_tree(db, file)
        .iter()
        .position(|&candidate| candidate == member);
    (file_order.get(&file).copied(), item_order)
}

/// What a cyclic-group member exports to its readers: the scheme `global_scheme` serves and
/// the bindings `statement_binding_scheme` serves.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub struct MemberExports<'db> {
    pub scheme: types::TypeScheme<'db>,
    pub top_level_bindings: ThinVec<(Symbol, types::TypeScheme<'db>)>,
    /// Whether an `Unknown` in these exports may come from the fixpoint's seed rather than from
    /// the code: the seed itself, or a member that read a pending export and still carries an
    /// `Unknown`. A reader treats such an `Unknown` as a value not computed yet.
    pub pending: bool,
}

/// Independent of which member was queried first: each round re-checks every member in the
/// group's solve order against the latest exports, a member whose built exports grow is
/// widened, and members still changing at the cap pin to `Unknown`. Members are checked
/// directly, never via `item_check`, so no salsa cycle forms.
#[salsa::tracked(
    returns(ref),
    cycle_fn = scc_exports_recover,
    cycle_initial = scc_exports_initial
)]
pub(crate) fn scc_exports<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    representative: Item<'db>,
) -> FxHashMap<Item<'db>, MemberExports<'db>> {
    let mut exports = unknown_group_exports(db, files, representative);
    let Some(members) = item_group(db, files, representative) else {
        return exports;
    };
    // Each member reads the exports its predecessors in the round just wrote, so a chain of
    // calls settles in one round when it is solved callee first, whatever its length.
    let order = solve_order(db, members);
    let mut widened: FxHashMap<Item<'db>, Widening> = FxHashMap::default();
    for round in 0..SCHEME_ROUND_CAP {
        let mut changed = false;
        for &item in &order {
            let globals = SalsaGlobals::for_item(db, item, Some(&exports));
            let check = check_item_against(db, item, &globals);
            let mut next = member_exports(db, check, globals.pending_reads.get() > 0);
            let previous = exports.get(&item);
            let widening = widened.get(&item).copied();
            if round >= WIDENING_ROUND
                && let Some(previous) = previous
                && widening != Some(Widening::Everything)
                && exports_grew(db, previous, &widen(db, next.clone(), widening), widening)
            {
                let wider = match widening {
                    None => Widening::Result,
                    Some(_) => Widening::Everything,
                };
                widened.insert(item, wider);
            }
            if let Some(&widening) = widened.get(&item) {
                next = widen(db, next, Some(widening));
            }
            if previous != Some(&next) {
                exports.insert(item, next);
                changed = true;
            }
        }
        if !changed {
            return exports;
        }
    }
    // Pinning every member is the only entry-order-free refusal.
    unknown_group_exports(db, files, representative)
}

/// From this round on, a member whose built exports grow is widened: such a type, a record
/// holding the results of the group's own calls, grows without bound
/// (`.agents/memory/decisions/type-checker.md`, "A recursive group widens an export that keeps
/// growing").
const WIDENING_ROUND: u32 = 2;

/// How far a member's exports are widened. Once widened, a member stays widened for the rest
/// of the solve, so the group cannot oscillate between a large type and its collapse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Widening {
    /// A function's result is `Unknown`, and its parameters stay.
    Result,
    /// Every export is `Unknown`.
    Everything,
}

fn widen<'db>(
    db: &'db dyn Db,
    mut exports: MemberExports<'db>,
    widening: Option<Widening>,
) -> MemberExports<'db> {
    let Some(widening) = widening else {
        return exports;
    };
    let unknown = types::unknown(db);
    exports.scheme.body = match (widening, exports.scheme.body.kind(db)) {
        (Widening::Result, types::TyKind::Function(function)) => {
            let mut function: types::FunctionType<'db> = **function;
            function.ret = unknown;
            types::Ty::new(db, types::TyKind::Function(&function))
        }
        _ => unknown,
    };
    for (_, binding) in &mut exports.top_level_bindings {
        *binding = types::TypeScheme::monomorphic(unknown);
    }
    exports
}

/// Whether an export of `next` is larger than the same export of `previous` that was already a
/// type of its own. A finite type can arrive late, after several back edges, and arriving from
/// the seed's `Unknown` is not growth; a type that nests the group's own results grows from one
/// built type to a larger one every round. A function's result is measured until it is widened,
/// and the whole function, parameters included, after.
fn exports_grew<'db>(
    db: &'db dyn Db,
    previous: &MemberExports<'db>,
    next: &MemberExports<'db>,
    widening: Option<Widening>,
) -> bool {
    let surface = |ty: types::Ty<'db>| match (widening, ty.kind(db)) {
        (None, types::TyKind::Function(function)) => function.ret,
        _ => ty,
    };
    let grew = |previous: types::Ty<'db>, next: types::Ty<'db>| {
        let previous = types::type_size(db, previous);
        previous > 1 && types::type_size(db, next) > previous
    };
    if grew(surface(previous.scheme.body), surface(next.scheme.body)) {
        return true;
    }
    next.top_level_bindings.iter().any(|(name, binding)| {
        previous
            .top_level_bindings
            .iter()
            .find(|(previous_name, _)| previous_name == name)
            .is_some_and(|(_, previous)| grew(previous.body, binding.body))
    })
}

/// The group's members callees first: a depth-first walk of the edges inside the group from
/// its first member, in post-order. It depends only on the group and its edges, never on which
/// member was queried first.
fn solve_order<'db>(db: &'db dyn Db, members: &[Item<'db>]) -> Vec<Item<'db>> {
    let mut order = Vec::with_capacity(members.len());
    let mut unvisited: FxHashSet<Item<'db>> = members.iter().copied().collect();
    for &root in members {
        if !unvisited.remove(&root) {
            continue;
        }
        let mut work: Vec<(Item<'db>, usize)> = vec![(root, 0)];
        while let Some((node, cursor)) = work.last_mut() {
            let edges = item_interface_edges(db, *node);
            if let Some(&target) = edges.get(*cursor) {
                *cursor += 1;
                if unvisited.remove(&target) {
                    work.push((target, 0));
                }
                continue;
            }
            order.push(*node);
            work.pop();
        }
    }
    order
}

fn member_exports<'db>(
    db: &'db dyn Db,
    check: Option<check::ItemCheck<'db>>,
    read_pending: bool,
) -> MemberExports<'db> {
    let unknown = || types::TypeScheme::monomorphic(types::unknown(db));
    match check {
        Some(check) => {
            let scheme = check.scheme.unwrap_or_else(unknown);
            let pending = read_pending
                && (types::contains_unknown(db, scheme.body)
                    || check
                        .top_level_bindings
                        .iter()
                        .any(|(_, binding)| types::contains_unknown(db, binding.body)));
            MemberExports {
                scheme,
                top_level_bindings: check.top_level_bindings,
                pending,
            }
        }
        None => MemberExports {
            scheme: unknown(),
            top_level_bindings: ThinVec::new(),
            pending: read_pending,
        },
    }
}

/// The fixpoint's starting point and its refusal: every surface a member exports is `Unknown`.
fn unknown_group_exports<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    representative: Item<'db>,
) -> FxHashMap<Item<'db>, MemberExports<'db>> {
    let unknown = types::TypeScheme::monomorphic(types::unknown(db));
    item_group(db, files, representative)
        .map(|members| {
            members
                .iter()
                .map(|&item| {
                    let top_level_bindings = item_top_level_names(db, item)
                        .map(|name| (name, unknown.clone()))
                        .collect();
                    let exports = MemberExports {
                        scheme: unknown.clone(),
                        top_level_bindings,
                        pending: true,
                    };
                    (item, exports)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn scc_exports_initial<'db>(
    db: &'db dyn Db,
    _id: salsa::Id,
    files: ProjectFiles,
    representative: Item<'db>,
) -> FxHashMap<Item<'db>, MemberExports<'db>> {
    unknown_group_exports(db, files, representative)
}

/// Backstop for edges the static graph cannot see (a name the checker constructs, such
/// as an S3 method), which re-enter this group through `global_scheme`.
fn scc_exports_recover<'db>(
    db: &'db dyn Db,
    _cycle: &salsa::Cycle,
    last_provisional: &FxHashMap<Item<'db>, MemberExports<'db>>,
    value: FxHashMap<Item<'db>, MemberExports<'db>>,
    files: ProjectFiles,
    representative: Item<'db>,
) -> FxHashMap<Item<'db>, MemberExports<'db>> {
    // Refuse on the first disagreement: salsa iterating this query would multiply the
    // group's own bounded rounds and can exhaust memory.
    if &value == last_provisional {
        return value;
    }
    unknown_group_exports(db, files, representative)
}

fn check_item_against<'db>(
    db: &'db dyn Db,
    item: Item<'db>,
    globals: &dyn check::GlobalEnv<'db>,
) -> Option<check::ItemCheck<'db>> {
    let module = item_hir(db, item).as_ref()?;
    let naming = item_naming(db, item).as_ref()?;
    let annotations = item_annotations(db, item);
    let rewrite = code_rewritten_later(db, item);
    let mut check = check::check_item_with_annotation(
        db,
        module,
        naming,
        annotations.root.as_deref(),
        &annotations.expressions,
        Some(globals),
        file_is_strict(db, *item.file(db)),
        *file_holds_ry_values(db, *item.file(db)),
        rewrite == Some(CodeRewrite::Body),
    );
    // The new parameter list is computed (lme4's `formals(g) <- c(formals(g), list(...))`), so
    // a call may pass any argument, and the body it runs keeps its result.
    if rewrite == Some(CodeRewrite::Formals)
        && let Some(scheme) = check.scheme.as_mut()
        && let types::TyKind::Function(function) = scheme.body.kind(db)
    {
        let any_arguments = types::RestParameter {
            element: types::any(db),
            preceding_named: 0,
        };
        scheme.body = types::Ty::new(
            db,
            types::TyKind::Function(&types::FunctionType::declared(
                &[],
                &[],
                Some(any_arguments),
                function.ret,
            )),
        );
    }
    Some(check)
}

/// What a top-level `body(name) <-` or `formals(name) <-` replaces in a function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, salsa::SalsaValue)]
enum CodeRewrite {
    Body,
    Formals,
}

/// What the file's last top-level write of the item's name rewrites, when that write is
/// `body(name) <- ...` or `formals(name) <- ...` in another item. After a body rewrite the
/// item's value is a template whose code R replaces before anything calls it. A formals
/// rewrite keeps the body, so that body still runs as written, but its calls follow the new
/// parameter list.
fn code_rewritten_later<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<CodeRewrite> {
    let name = item.name(db)?;
    // The file's list is empty almost always, so an ordinary value never reads the file's
    // binders, which change whenever an item is inserted.
    if !file_code_rewrites(db, *item.file(db)).contains(&name) {
        return None;
    }
    let writer = frame_binder(db, item, types::Name::new(db, name), true)?;
    match code_rewrite_target(db, writer)? {
        (target, rewrite) if writer != item && target == name => match rewrite {
            CodeRewrite::Body => (*item.kind(db) == ItemKind::Value).then_some(rewrite),
            CodeRewrite::Formals => Some(rewrite),
        },
        _ => None,
    }
}

/// The names a top-level `body(name) <-` or `formals(name) <-` of the file rewrites. It
/// backdates on every edit that adds or removes no such write.
#[salsa::tracked(returns(ref))]
fn file_code_rewrites(db: &dyn Db, file: SourceFile) -> ThinVec<Symbol> {
    let mut names: ThinVec<Symbol> = item_tree(db, file)
        .iter()
        .filter(|&&item| item_syntax_flags(db, item).rewrites_code)
        .filter_map(|&item| code_rewrite_target(db, item).map(|(name, _)| name))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

fn code_rewrite_target<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<(Symbol, CodeRewrite)> {
    let module = item_hir(db, item).as_ref()?;
    let ExpressionKind::Assign { mut target, .. } = *module.kind(module.root?) else {
        return None;
    };
    while let ExpressionKind::Index { target: inner, .. }
    | ExpressionKind::Field { target: inner, .. } = *module.kind(target)
    {
        target = inner;
    }
    let ExpressionKind::Call { callee, arguments } = *module.kind(target) else {
        return None;
    };
    let head = match *module.kind(callee) {
        ExpressionKind::NameRef(head) => head,
        ExpressionKind::Namespace {
            package: Some(package),
            name: Some(name),
            ..
        } if package.as_str() == "base" => name,
        _ => return None,
    };
    let rewrite = match head.as_str() {
        "body" => CodeRewrite::Body,
        "formals" => CodeRewrite::Formals,
        _ => return None,
    };
    match module.kind(module[arguments].first()?.value?) {
        ExpressionKind::NameRef(read) => Some((*read, rewrite)),
        _ => None,
    }
}

/// Always `item_check`'s scheme, so export and hover share one source of truth.
#[salsa::tracked(
    returns(clone),
    cycle_fn = global_scheme_recover,
    cycle_initial = global_scheme_initial
)]
pub fn global_scheme<'db>(db: &'db dyn Db, item: Item<'db>) -> types::TypeScheme<'db> {
    item_check(db, item)
        .and_then(|check| check.scheme.clone())
        .unwrap_or_else(|| types::TypeScheme::monomorphic(types::unknown(db)))
}

fn global_scheme_initial<'db>(
    db: &'db dyn Db,
    _id: salsa::Id,
    _item: Item<'db>,
) -> types::TypeScheme<'db> {
    types::TypeScheme::monomorphic(types::unknown(db))
}

/// A scheme still changing after this many rounds pins to `Unknown`.
const SCHEME_ROUND_CAP: u32 = 16;

fn global_scheme_recover<'db>(
    db: &'db dyn Db,
    cycle: &salsa::Cycle,
    last_provisional: &types::TypeScheme<'db>,
    value: types::TypeScheme<'db>,
    _item: Item<'db>,
) -> types::TypeScheme<'db> {
    if &value == last_provisional {
        return value;
    }
    if cycle.iteration() >= SCHEME_ROUND_CAP {
        return types::TypeScheme::monomorphic(types::unknown(db));
    }
    value
}

#[salsa::tracked(
    returns(as_ref),
    cycle_fn = item_check_recover,
    cycle_initial = item_check_initial
)]
pub fn item_check<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<check::ItemCheck<'db>> {
    // Recursion depth follows the longest chain of definitions each reading the next
    // (thousands of `df <- step(df)` rebindings), so no fixed stack bounds it.
    stacker::maybe_grow(256 * 1024, 16 * 1024 * 1024, || check_item(db, item))
}

fn check_item<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<check::ItemCheck<'db>> {
    // A cyclic-group member reads its fellow members' exports from the group's fixpoint,
    // never through `global_scheme`: that read would close a salsa cycle, and salsa backdates
    // a cycle's head but not its other queries, so an edit that breaks the cycle while
    // keeping a member's value re-executes that member with an older `changed_at` than its
    // memo holds, which salsa rejects.
    let group = ProjectFiles::try_get(db).and_then(|files| {
        let representative = *item_group(db, files, item)?.first()?;
        Some(scc_exports(db, files, representative))
    });
    let mut check = check_item_against(db, item, &SalsaGlobals::for_item(db, item, group))?;
    // The exports are the group's fixpoint values, not this check's, which differ once the
    // round cap pins the group.
    if let Some(exports) = group.and_then(|group| group.get(&item)) {
        check.top_level_bindings = exports.top_level_bindings.clone();
        if check.scheme.is_some() {
            check.scheme = Some(exports.scheme.clone());
            // A clean body whose export still carries `Unknown` owes it to the cycle itself,
            // so strict mode marks the whole binding.
            if check.errors.is_empty()
                && check.strict_origins.is_empty()
                && file_is_strict(db, *item.file(db))
                && types::contains_unknown(db, exports.scheme.body)
                && let Some(module) = item_hir(db, item)
                && let Some(root) = module.root
                && let Some(name) = item.name(db)
            {
                check.strict_origins.push(check::StrictOrigin {
                    expression: root,
                    range: module.range(root),
                    kind: check::StrictOriginKind::RecursiveUnknown(name.as_str().to_owned()),
                });
            }
        }
    }
    Some(check)
}

fn item_check_initial<'db>(
    _db: &'db dyn Db,
    _id: salsa::Id,
    _item: Item<'db>,
) -> Option<check::ItemCheck<'db>> {
    None
}

fn item_check_recover<'db>(
    db: &'db dyn Db,
    cycle: &salsa::Cycle,
    last_provisional: &Option<check::ItemCheck<'db>>,
    value: Option<check::ItemCheck<'db>>,
    _item: Item<'db>,
) -> Option<check::ItemCheck<'db>> {
    if &value == last_provisional {
        return value;
    }
    // `item_check` is the head salsa iterates when a definition reads its own scheme, so the
    // round cap lives here. Pin from the previous value, never this round's: the check's
    // other fields keep moving, so the equality test above would never pass.
    if cycle.iteration() >= SCHEME_ROUND_CAP {
        return last_provisional
            .clone()
            .or(value)
            .map(|check| refuse_check(db, check));
    }
    value
}

/// Both export surfaces cut to `Unknown`; findings inside the item are kept. Must be
/// idempotent so the recovery above terminates (`refusal_is_idempotent` pins it).
fn refuse_check<'db>(db: &'db dyn Db, check: check::ItemCheck<'db>) -> check::ItemCheck<'db> {
    let refused = types::TypeScheme::monomorphic(types::unknown(db));
    check::ItemCheck {
        scheme: Some(refused.clone()),
        top_level_bindings: check
            .top_level_bindings
            .iter()
            .map(|(name, _)| (*name, refused.clone()))
            .collect(),
        ..check
    }
}

/// The globals one item's check reads. The names the item spells resolve through its
/// [`item_links`], and a name the check constructs (a synthesized S3 method's, say) through a
/// per-name query, so the check depends on exactly the names it reads.
struct SalsaGlobals<'db, 'a> {
    db: &'db dyn Db,
    item: Item<'db>,
    /// The exports of the item's cyclic group, which stand in for the queries that serve a
    /// member's: reading a member through salsa would re-enter the group.
    group: Option<&'a FxHashMap<Item<'db>, MemberExports<'db>>>,
    files: Option<ProjectFiles>,
    file: SourceFile,
    // Read once: a body looks up hundreds of names, and each salsa read of an input field or a
    // memo records a dependency edge.
    kind: DocumentKind,
    command: Option<u32>,
    sources_files: bool,
    definitions: TypeDefinitions<'db>,
    library: Option<&'db stubs::StubLibrary<'db>>,
    links: &'db ItemLinks<'db>,
    /// The scheme each linked name resolved to in this check, at twice the name's position
    /// plus one for a deferred read. A body reads the same few globals many times, and
    /// resolving one reads the binder's check through salsa and copies its scheme.
    schemes: RefCell<Vec<Option<ResolvedScheme<'db>>>>,
    /// How many reads served a pending group export ([`MemberExports::pending`]).
    pending_reads: Cell<usize>,
}

/// A global's scheme as one check resolved it, and whether the read served a pending group
/// export ([`MemberExports::pending`]), which a cached read must count again.
#[derive(Clone)]
struct ResolvedScheme<'db> {
    scheme: Option<types::TypeScheme<'db>>,
    pending: bool,
}

/// The type definitions a file sees, looked up one name at a time: a script's own
/// declarations, which are visible to itself alone, shadow the project's, and the project's
/// shadow the stubs'. A merged map per file would copy every visible definition into every
/// file that reads one, which costs time and memory in proportion to files times types.
#[derive(Clone, Copy)]
pub struct TypeDefinitions<'db> {
    file: SourceFile,
    command: Option<u32>,
    package_file: bool,
    files: Option<ProjectFiles>,
    library: Option<&'db stubs::StubLibrary<'db>>,
}

impl std::fmt::Debug for TypeDefinitions<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TypeDefinitions")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

impl<'db> TypeDefinitions<'db> {
    /// Fetches what every lookup needs once, because a checker asks about hundreds of names
    /// per item and each salsa fetch records a dependency edge.
    pub fn of(db: &'db dyn Db, file: SourceFile) -> Self {
        Self {
            file,
            command: *file.command(db),
            package_file: *file.kind(db) == DocumentKind::Package,
            files: ProjectFiles::try_get(db),
            library: stubs::stubs(db),
        }
    }

    pub fn library(self) -> Option<&'db stubs::StubLibrary<'db>> {
        self.library
    }

    pub fn get(
        self,
        db: &'db dyn Db,
        name: types::Name<'db>,
    ) -> Option<&'db annotations::NamedDefinition<'db>> {
        // A package file's definitions are the project's, unless there is no project.
        if (self.files.is_none() || !self.package_file)
            && let Some(definition) = file_type_definitions(db, self.file)
                .iter()
                .rev()
                .find(|definition| definition.name == name)
        {
            return Some(definition);
        }
        if let Some(command) = self.command
            && let Some(definition) = session::type_definition(db, command, name)
        {
            return Some(definition);
        }
        if let Some(files) = self.files
            && let Some(definition) = project_type_definition(db, files, name)
        {
            if definition
                .opaque
                .is_some_and(|opaque| opaque.home != Some(self.file))
            {
                return hidden_type_definition(db, files, name).as_ref();
            }
            return Some(definition);
        }
        self.library?.type_definitions.get(&name)
    }
}

/// One name's project definition, so that an edit to one `@type` re-verifies only the
/// readers of that name.
#[salsa::tracked(returns(as_ref))]
fn project_type_definition<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    name: types::Name<'db>,
) -> Option<annotations::NamedDefinition<'db>> {
    project_type_definitions(db, files).get(&name).cloned()
}

/// An `opaque` definition as every file but its home reads it: with no representation.
#[salsa::tracked(returns(ref))]
fn hidden_type_definition<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    name: types::Name<'db>,
) -> Option<annotations::NamedDefinition<'db>> {
    let mut definition = project_type_definition(db, files, name).cloned()?;
    definition.body = types::unknown(db);
    definition.opaque.as_mut()?.hidden = true;
    Some(definition)
}

/// The classes with arithmetic methods a file sees: the stubs', the package's and the file's
/// own. A question asks each layer in turn, so no file holds a merged copy of the others.
#[derive(Debug, Clone, Copy)]
pub struct ArithmeticClasses<'db> {
    layers: [Option<&'db stubs::SymbolSet>; 3],
    /// The stubs' classes whose declared arithmetic takes the class on both sides, and the
    /// class two of another subtract to.
    stub: &'db StubClassArithmetic,
}

impl<'db> ArithmeticClasses<'db> {
    /// Whether `C + C` is arithmetic for the class, which is what a `numeric` bound promises
    /// its type: `Date` declares `+.Date` for a date and a number, never for two dates. A
    /// project's own method is unannotated, so its class counts as closed.
    pub fn closed_under_arithmetic(self, class: impl stubs::SymbolKey) -> bool {
        class.symbol().is_some_and(|class| {
            self.stub.closed.contains(class)
                || self.layers[1..]
                    .iter()
                    .flatten()
                    .any(|layer| layer.contains(class))
        })
    }

    /// The class the stubs' `-` method gives for two values of `class` when the class is not
    /// closed under arithmetic: `difftime` for two dates.
    pub fn difference(self, class: impl stubs::SymbolKey) -> Option<Symbol> {
        let class = class.symbol()?;
        self.stub
            .differences
            .iter()
            .find_map(|&(of, difference)| (of == class).then_some(difference))
    }

    pub fn contains(self, class: impl stubs::SymbolKey) -> bool {
        class.symbol().is_some_and(|class| {
            self.layers
                .iter()
                .flatten()
                .any(|layer| layer.contains(class))
        })
    }

    /// Each class once, in no particular order.
    pub fn iter(self) -> impl Iterator<Item = Symbol> + 'db {
        let layers = self.layers;
        layers
            .into_iter()
            .enumerate()
            .filter_map(|(index, layer)| Some((index, layer?)))
            .flat_map(move |(index, layer)| {
                layer.iter().filter(move |&class| {
                    !layers
                        .iter()
                        .take(index)
                        .flatten()
                        .any(|earlier| earlier.contains(class))
                })
            })
    }
}

fn visible_arithmetic_classes(db: &dyn Db, file: SourceFile) -> ArithmeticClasses<'_> {
    ArithmeticClasses {
        layers: [
            Some(stub_arithmetic_classes(db)),
            ProjectFiles::try_get(db).map(|files| project_arithmetic_classes(db, files)),
            Some(file_arithmetic_classes(db, file)),
        ],
        stub: stub_class_arithmetic(db),
    }
}

/// A project's `+.string` method dispatches on a class attribute that `class(x) <- "string"`
/// sets on a plain list, which no type tracks, so arithmetic on a list may be that method.
#[salsa::tracked]
fn has_untracked_arithmetic_class(db: &dyn Db, file: SourceFile) -> bool {
    let definitions = TypeDefinitions::of(db, file);
    let tracked = |class: Symbol| definitions.get(db, types::Name::new(db, class)).is_some();
    ProjectFiles::try_get(db)
        .map(|files| project_arithmetic_classes(db, files))
        .into_iter()
        .flat_map(stubs::SymbolSet::iter)
        .chain(file_arithmetic_classes(db, file).iter())
        .any(|class| !tracked(class))
        || *file_registers_arithmetic_method(db, file)
        || ProjectFiles::try_get(db)
            .is_some_and(|files| *project_registers_arithmetic_method(db, files))
}

#[salsa::tracked]
fn project_registers_arithmetic_method(db: &dyn Db, files: ProjectFiles) -> bool {
    files.files(db).iter().any(|&file| {
        *file.kind(db) == DocumentKind::Package && *file_registers_arithmetic_method(db, file)
    })
}

#[salsa::tracked]
fn file_registers_arithmetic_method(db: &dyn Db, file: SourceFile) -> bool {
    item_tree(db, file)
        .iter()
        .any(|&item| item_syntax_flags(db, item).registers_arithmetic_method)
}

/// Past this many conditional writers a slot is `Unknown`: each writer costs an item
/// check per read, and a union of dozens of unrelated types helps no diagnostic.
const CONDITIONAL_SLOT_JOIN_CAP: usize = 8;

/// Every top-level name the file's items bind, as `(name, position in the item tree, item)`
/// sorted by the name's symbol index and then position, so a lookup is a binary search over
/// integers rather than a scan of the item list. Only each name's run is ever read, so the
/// order between names may differ between runs. One exactly sized array, because every file keeps it for the whole run, and a
/// map of per-name vectors cost four times the memory.
#[salsa::tracked(returns(ref))]
fn file_binders<'db>(db: &'db dyn Db, file: SourceFile) -> ThinVec<(Symbol, u32, Item<'db>)> {
    let mut binders = Vec::new();
    for (index, &item) in item_tree(db, file).iter().enumerate() {
        let index = u32::try_from(index).expect("a file holds fewer than u32::MAX items");
        let own_name = item.name(db);
        if let Some(name) = own_name {
            binders.push((name, index, item));
        }
        for name in item_top_level_names(db, item) {
            if own_name != Some(name) {
                binders.push((name, index, item));
            }
        }
    }
    binders.sort_unstable_by_key(|&(name, index, _)| (name.index(), index));
    ThinVec::from(binders)
}

/// The item whose top-level write of `name` a read in `item` sees, as [`frame_binder`] decides
/// it, for editor features that follow a read to the value it finds.
pub fn reaching_writer<'db>(
    db: &'db dyn Db,
    item: Item<'db>,
    name: &str,
    deferred: bool,
) -> Option<Item<'db>> {
    frame_binder(db, item, types::Name::new(db, name), deferred)
}

/// An immediate read sees the nearest earlier writer in the file (R sources top-down).
/// A deferred read (inside a closure) sees the file's last writer in a script; in a
/// package it sees the project-wide winner instead, so callers skip this query. In a test
/// file it sees the reading statement's own writer first: each `test_that` block runs in its
/// own environment, so a helper it defines is the one its closures call.
#[salsa::tracked(returns(copy))]
fn frame_binder<'db>(
    db: &'db dyn Db,
    item: Item<'db>,
    name: types::Name<'db>,
    deferred: bool,
) -> Option<Item<'db>> {
    FrameBinders::of(db, item).binder(name.symbol(), deferred)
}

/// What every binder lookup of one item reads, fetched once: each salsa read records a
/// dependency edge, and an item looks up dozens of names.
struct FrameBinders<'db> {
    item: Item<'db>,
    binders: &'db [(Symbol, u32, Item<'db>)],
    test: bool,
    /// The item's position in its file's item tree.
    position: usize,
}

impl<'db> FrameBinders<'db> {
    fn of(db: &'db dyn Db, item: Item<'db>) -> FrameBinders<'db> {
        let file = *item.file(db);
        FrameBinders {
            item,
            binders: file_binders(db, file),
            test: matches!(
                *file.kind(db),
                DocumentKind::Test | DocumentKind::TestHelper
            ),
            position: item_tree_positions(db, file)
                .get(&item.as_id())
                .map_or_else(|| item_tree(db, file).len(), |&position| position as usize),
        }
    }

    fn binder(&self, name: Symbol, deferred: bool) -> Option<Item<'db>> {
        let key = name.index();
        let start = self
            .binders
            .partition_point(|&(binder, _, _)| binder.index() < key);
        let length = self.binders[start..].partition_point(|&(binder, _, _)| binder == name);
        let binders = &self.binders[start..start + length];
        if deferred && self.test && binders.iter().any(|&(_, _, binder)| binder == self.item) {
            return Some(self.item);
        }
        let visible = match deferred {
            true => binders,
            false => {
                &binders[..binders.partition_point(|&(_, at, _)| (at as usize) < self.position)]
            }
        };
        visible.last().map(|&(_, _, item)| item)
    }
}

impl<'db, 'a> SalsaGlobals<'db, 'a> {
    fn for_item(
        db: &'db dyn Db,
        item: Item<'db>,
        group: Option<&'a FxHashMap<Item<'db>, MemberExports<'db>>>,
    ) -> SalsaGlobals<'db, 'a> {
        let file = *item.file(db);
        SalsaGlobals {
            db,
            item,
            group,
            files: ProjectFiles::try_get(db),
            file,
            kind: *file.kind(db),
            command: *file.command(db),
            sources_files: !sourced_files(db, file).is_empty(),
            definitions: TypeDefinitions::of(db, file),
            library: stubs::stubs(db),
            links: item_links(db, item),
            schemes: RefCell::default(),
            pending_reads: Cell::new(0),
        }
    }

    /// What a read of `name` sees outside the item.
    fn bindings(&self, name: Symbol, deferred: bool) -> NameBindings<'db, 'db> {
        let Some(position) = self.links.position(name) else {
            return self.unlinked_bindings(name, deferred);
        };
        let bindings = self.links.bindings(position, deferred);
        if syntax::testing::invariants_enabled() {
            assert!(
                bindings.reads_like(self.unlinked_bindings(name, deferred)),
                "the link of `{name}` disagrees with its per-name projections"
            );
        }
        bindings
    }

    /// [`ItemLinks::bindings`] for a name the item's naming does not list, each binding
    /// through its own per-name query.
    fn unlinked_bindings(&self, name: Symbol, deferred: bool) -> NameBindings<'db, 'db> {
        let layer = |test: bool| match self.files {
            Some(_) => name_layer(self.db, name, test),
            None => NameLayer::default(),
        };
        let frame_binder = || {
            frame_binder(
                self.db,
                self.item,
                types::Name::new(self.db, name),
                deferred,
            )
        };
        let package = layer(false);
        let test = match self.kind {
            DocumentKind::Test | DocumentKind::TestHelper => layer(true),
            _ => NameLayer::default(),
        };
        // A name a check constructs for itself (the S3 method `Ops.Date` of an operand's
        // class) is bound almost nowhere, and an item asks for dozens of them, so a
        // `frame_binder` memo for each would outnumber every other memo. A package file
        // needs none: each top-level name it binds is a definition or a conditional write of
        // the package layer, so a name that layer does not bind has no binder in the file.
        // The helper files' layer holds a helper file's names the same way. A test file or a
        // script has no layer over its own names and asks.
        let unbound = self.links.file_in_project()
            && match self.kind {
                DocumentKind::Package => !package.binds(),
                DocumentKind::TestHelper => !test.binds(),
                _ => false,
            };
        if unbound && syntax::testing::invariants_enabled() {
            assert_eq!(
                frame_binder(),
                None,
                "the layer of the item's file does not bind `{name}`, yet the file does"
            );
        }
        NameBindings {
            frame: match unbound || (deferred && self.kind == DocumentKind::Package) {
                true => None,
                false => frame_binder(),
            },
            sourced: match self.sources_files {
                true => *sourced_name_definition(self.db, self.file, name),
                false => None,
            },
            test,
            package,
        }
    }

    fn item_scheme(&self, item: Item<'db>) -> types::TypeScheme<'db> {
        match self.group.and_then(|group| group.get(&item)) {
            Some(exports) => {
                self.note_pending(exports);
                exports.scheme.clone()
            }
            None => global_scheme(self.db, item),
        }
    }

    fn note_pending(&self, exports: &MemberExports<'db>) {
        if exports.pending {
            self.pending_reads.set(self.pending_reads.get() + 1);
        }
    }

    fn statement_scheme(&self, item: Item<'db>, name: Symbol) -> Option<types::TypeScheme<'db>> {
        let Some(exports) = self.group.and_then(|group| group.get(&item)) else {
            return statement_binding_scheme(self.db, item, types::Name::new(self.db, name));
        };
        self.note_pending(exports);
        exports
            .top_level_bindings
            .iter()
            .find(|(binding, _)| *binding == name)
            .map(|(_, scheme)| scheme.clone())
    }

    fn source_scheme(
        &self,
        source: Source<'_, 'db>,
        name: Symbol,
    ) -> Option<types::TypeScheme<'db>> {
        match source {
            Source::Definition(item) => Some(self.item_scheme(item)),
            Source::Statement(item) => self.statement_scheme(item, name),
            Source::Conditional(writers) if writers.len() > CONDITIONAL_SLOT_JOIN_CAP => {
                Some(types::TypeScheme::monomorphic(types::unknown(self.db)))
            }
            Source::Conditional(writers) => {
                let mut schemes: Vec<types::TypeScheme<'db>> = writers
                    .iter()
                    .filter_map(|&item| self.statement_scheme(item, name))
                    .collect();
                match schemes.len() {
                    0 => None,
                    1 => schemes.pop(),
                    _ => {
                        let bodies: Vec<Ty<'db>> =
                            schemes.into_iter().map(|scheme| scheme.body).collect();
                        Some(types::TypeScheme::monomorphic(types::union_of(
                            self.db, bodies,
                        )))
                    }
                }
            }
        }
    }

    fn layer_scheme(
        &self,
        layer: NameLayer<'_, 'db>,
        name: Symbol,
    ) -> Option<types::TypeScheme<'db>> {
        self.source_scheme(layer_source(layer.winner, layer.conditional_writers)?, name)
    }

    /// The binder in the item's own file, or for a console command, in the session before it.
    fn frame_definition(
        &self,
        name: Symbol,
        deferred: bool,
        bindings: NameBindings<'_, 'db>,
    ) -> Option<Item<'db>> {
        match self.command {
            Some(command) => session::binder(self.db, command, name, deferred, bindings.frame),
            None => bindings.frame,
        }
    }

    fn binder_scheme(&self, item: Item<'db>, name: Symbol) -> Option<types::TypeScheme<'db>> {
        self.source_scheme(binder_source(self.db, item, name.as_str()), name)
    }

    fn lookup_scheme(&self, name: Symbol, deferred: bool) -> Option<types::TypeScheme<'db>> {
        let bindings = self.bindings(name, deferred);
        if let Some(item) = self.frame_definition(name, deferred, bindings)
            && let Some(scheme) = self.binder_scheme(item, name)
        {
            return Some(scheme);
        }
        if let Some(scheme) = bindings
            .layers()
            .find_map(|layer| self.layer_scheme(layer, name))
        {
            return Some(scheme);
        }
        // A plain-value read of an overloaded stub takes the last candidate: the corpus orders
        // candidates specific-first, so the last is the most general.
        self.bare_library_candidates(name)?.last().cloned()
    }

    /// The shipped declarations a bare `name` reaches, which leave out the standard library's
    /// when `[check] prelude` is off.
    fn bare_library_candidates(&self, name: Symbol) -> Option<&'db [types::TypeScheme<'db>]> {
        let library = self.library?;
        if stubs::outside_prelude(self.db, library, name) {
            return None;
        }
        library.schemes.get(name).map(Vec::as_slice)
    }
}

impl<'db> check::GlobalEnv<'db> for SalsaGlobals<'db, '_> {
    fn scheme(&self, name: Symbol, deferred: bool) -> Option<types::TypeScheme<'db>> {
        let slot = self
            .links
            .position(name)
            .map(|position| 2 * position + usize::from(deferred));
        if let Some(slot) = slot
            && let Some(Some(resolved)) = self.schemes.borrow().get(slot)
        {
            if resolved.pending {
                self.pending_reads.set(self.pending_reads.get() + 1);
            }
            return resolved.scheme.clone();
        }
        let before = self.pending_reads.get();
        let scheme = self.lookup_scheme(name, deferred);
        if let Some(slot) = slot {
            let mut schemes = self.schemes.borrow_mut();
            if schemes.is_empty() {
                schemes.resize(2 * self.links.name_count(), None);
            }
            if let Some(resolved) = schemes.get_mut(slot) {
                *resolved = Some(ResolvedScheme {
                    scheme: scheme.clone(),
                    pending: self.pending_reads.get() != before,
                });
            }
        }
        scheme
    }

    fn pending_reads(&self) -> usize {
        self.pending_reads.get()
    }

    fn defined_in_project(&self, name: Symbol, deferred: bool) -> bool {
        let bindings = self.bindings(name, deferred);
        self.frame_definition(name, deferred, bindings).is_some()
            || bindings.layers().any(NameLayer::binds)
    }

    fn earlier_binding(&self, name: Symbol) -> Option<types::TypeScheme<'db>> {
        let bindings = self.bindings(name, false);
        if let Some(item) = self.frame_definition(name, false, bindings) {
            return self.binder_scheme(item, name);
        }
        Some(self.item_scheme(bindings.layers().find_map(|layer| layer.winner)?))
    }

    fn namespace_scheme(&self, name: Symbol) -> Option<types::TypeScheme<'db>> {
        if self.kind == DocumentKind::Package {
            return self.scheme(name, false);
        }
        if let Some(scheme) = self.layer_scheme(self.bindings(name, false).package, name) {
            return Some(scheme);
        }
        self.library?.schemes.get(name)?.last().cloned()
    }

    fn enclosing_scheme(&self, name: Symbol) -> Option<types::TypeScheme<'db>> {
        if self.kind == DocumentKind::Package {
            return None;
        }
        self.bindings(name, false)
            .layers()
            .find_map(|layer| self.layer_scheme(layer, name))
    }

    fn library_candidates(&self, name: Symbol) -> Option<&'db [types::TypeScheme<'db>]> {
        let library = self.library?;
        if stubs::outside_prelude(self.db, library, name) {
            return None;
        }
        match library.schemes.get(name) {
            Some(candidates) => Some(candidates),
            None => library.known_exports.contains(name).then_some(&[]),
        }
    }

    fn overloads(&self, name: Symbol, deferred: bool) -> Option<&'db [types::TypeScheme<'db>]> {
        let candidates = self.bare_library_candidates(name)?;
        if candidates.len() < 2 {
            return None;
        }
        // A project definition shadows the stub set, disabling per-call overload selection.
        let bindings = self.bindings(name, deferred);
        if self.frame_definition(name, deferred, bindings).is_some()
            || bindings.layers().any(|layer| layer.winner.is_some())
        {
            return None;
        }
        Some(candidates)
    }

    fn type_definitions(&self) -> TypeDefinitions<'db> {
        self.definitions
    }

    fn arithmetic_classes(&self) -> ArithmeticClasses<'db> {
        visible_arithmetic_classes(self.db, self.file)
    }

    fn has_untracked_arithmetic_class(&self) -> bool {
        *has_untracked_arithmetic_class(self.db, self.file)
    }

    fn defines_dollar_method(&self) -> bool {
        *file_defines_dollar_method(self.db, self.file)
            || ProjectFiles::try_get(self.db)
                .is_some_and(|files| *project_defines_dollar_method(self.db, files))
    }
}

#[salsa::tracked(returns(ref))]
fn stub_arithmetic_classes(db: &dyn Db) -> stubs::SymbolSet {
    let Some(library) = stubs::stubs(db) else {
        return stubs::SymbolSet::default();
    };
    arithmetic_classes_among(library.schemes.keys())
}

/// What the stubs declare about arithmetic between two values of one class.
#[derive(Debug, Clone, PartialEq, Eq, Default, salsa::SalsaValue)]
pub struct StubClassArithmetic {
    /// The classes with a `+` method candidate whose two operands both take the class,
    /// directly, through a class it extends, or as `Any`.
    closed: stubs::SymbolSet,
    /// Each class not in `closed` whose `-` method takes two of it and returns another class,
    /// with that class: two dates subtract to a `difftime`.
    differences: Vec<(Symbol, Symbol)>,
}

#[salsa::tracked(returns(ref))]
fn stub_class_arithmetic(db: &dyn Db) -> StubClassArithmetic {
    let Some(library) = stubs::stubs(db) else {
        return StubClassArithmetic::default();
    };
    let mut arithmetic = StubClassArithmetic::default();
    for class in stub_arithmetic_classes(db).iter() {
        let mut chain: Vec<types::Name<'_>> = vec![types::Name::new(db, class)];
        while let Some(definition) = chain
            .last()
            .and_then(|name| library.type_definitions.get(name))
            && let types::TyKind::Named(parent, _) = definition.body.kind(db)
            && !chain.contains(parent)
        {
            chain.push(*parent);
        }
        let takes_class = |ty: types::Ty<'_>| {
            let admits = |member: types::Ty<'_>| match member.kind(db) {
                types::TyKind::Any | types::TyKind::Unknown | types::TyKind::Rigid(_) => true,
                types::TyKind::Named(name, _) => chain.contains(name),
                _ => false,
            };
            match ty.kind(db) {
                types::TyKind::Union(members) => members.iter().any(|&member| admits(member)),
                _ => admits(ty),
            }
        };
        // The candidates of `prefix` methods for the class or an ancestor that take two of it.
        let both_sides = |prefixes: &[&str]| -> Vec<types::Ty<'_>> {
            chain
                .iter()
                .flat_map(|ancestor| {
                    prefixes.iter().filter_map(move |prefix| {
                        library
                            .schemes
                            .get(Symbol::new(&format!("{prefix}{}", ancestor.text(db))))
                    })
                })
                .flatten()
                .filter_map(|scheme| match scheme.body.kind(db) {
                    types::TyKind::Function(function) => {
                        let mut operands = function
                            .positional
                            .iter()
                            .copied()
                            .chain(function.named.iter().map(|parameter| parameter.ty));
                        (operands.next().is_some_and(takes_class)
                            && operands.next().is_some_and(takes_class))
                        .then_some(function.ret)
                    }
                    _ => None,
                })
                .collect()
        };
        // `+` stands for the arithmetic a bound promises: `-.Date` takes two dates, and their
        // difference is a `difftime`, not a date.
        if !both_sides(&["+.", "Arith.", "Ops."]).is_empty() {
            arithmetic.closed.insert(class);
            continue;
        }
        let difference = both_sides(&["-."])
            .into_iter()
            .find_map(|ret| match ret.kind(db) {
                types::TyKind::Named(name, []) => Some(name.symbol()),
                _ => None,
            });
        if let Some(difference) = difference {
            arithmetic.differences.push((class, difference));
        }
    }
    arithmetic
}

/// A union of the per-file sets, which are almost always empty, rather than a scan of every
/// project name: a new top-level name then costs one file's scan.
#[salsa::tracked(returns(ref))]
fn project_arithmetic_classes(db: &dyn Db, files: ProjectFiles) -> stubs::SymbolSet {
    let mut classes = stubs::SymbolSet::default();
    for &file in files.files(db) {
        if *file.kind(db) == DocumentKind::Package {
            classes.extend(file_arithmetic_classes(db, file).iter());
        }
    }
    classes
}

#[salsa::tracked]
fn project_defines_dollar_method(db: &dyn Db, files: ProjectFiles) -> bool {
    files.files(db).iter().any(|&file| {
        *file.kind(db) == DocumentKind::Package && *file_defines_dollar_method(db, file)
    })
}

#[salsa::tracked]
fn file_defines_dollar_method(db: &dyn Db, file: SourceFile) -> bool {
    file_definitions(db, file).iter().any(|(name, _)| {
        name.as_str()
            .strip_prefix("$.")
            .is_some_and(|class| !class.is_empty())
    })
}

#[salsa::tracked(returns(ref))]
fn file_arithmetic_classes(db: &dyn Db, file: SourceFile) -> stubs::SymbolSet {
    arithmetic_classes_among(file_definitions(db, file).iter().map(|(name, _)| *name))
}

fn arithmetic_classes_among(names: impl Iterator<Item = Symbol>) -> stubs::SymbolSet {
    let prefixes: Vec<String> = check::arithmetic_method_prefixes().collect();
    let mut classes = stubs::SymbolSet::default();
    for name in names {
        for prefix in &prefixes {
            if let Some(class) = name.as_str().strip_prefix(prefix.as_str())
                && !class.is_empty()
            {
                classes.insert(Symbol::new(class));
            }
        }
    }
    classes
}

/// File-absolute (edge-only, like [`item_node`]): the assignment target or the
/// `setGeneric` name string, recorded by [`item_spans`]. A query that reads it depends on
/// every span of the item's file, so only the file's own queries and editor requests do.
pub fn item_name_range<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<TextRange> {
    let file = *item.file(db);
    let index = *item_tree_positions(db, file).get(&item.as_id())?;
    item_spans(db, file).get(index as usize)?.name_range
}

/// The single reading of a statement's shape for both item identity and name range.
struct TopLevelDefinition {
    kind: ItemKind,
    name: String,
    name_range: TextRange,
}

fn top_level_definition(node: &SyntaxNode) -> Option<TopLevelDefinition> {
    use syntax::SyntaxKind;
    if let Some((name, name_range)) = set_generic_target(node) {
        return Some(TopLevelDefinition {
            kind: ItemKind::Function,
            name,
            name_range,
        });
    }
    if node.kind() != SyntaxKind::BINARY_EXPR {
        return None;
    }
    let binary = node.node_ref();
    let mut operator = None;
    let mut operands = binary
        .child_nodes()
        .filter(|child| is_expression_kind(child.kind()));
    let (lhs, rhs) = (operands.next(), operands.next());
    for child in binary.child_tokens() {
        if !child.kind().is_trivia() {
            operator = Some(child.kind());
            break;
        }
    }
    // `:=` binds nothing: R calls a function of that name (data.table, rlang).
    let (target, value) = match operator? {
        SyntaxKind::LESS_MINUS | SyntaxKind::EQ | SyntaxKind::LESS2_MINUS => (lhs, rhs),
        SyntaxKind::MINUS_GREATER | SyntaxKind::MINUS_GREATER2 => (rhs, lhs),
        _ => return None,
    };
    let target = target?;
    let name = match target.kind() {
        SyntaxKind::NAME => name_text(target.first_token()?.text()).into_owned(),
        SyntaxKind::LITERAL
            if target
                .first_token()
                .is_some_and(|token| token.kind() == SyntaxKind::STRING) =>
        {
            let text: String = target.child_tokens().map(|token| token.text()).collect();
            text.trim_matches(['"', '\'']).to_owned()
        }
        _ => return None,
    };
    let kind = match value.map(|value| value.kind()) {
        Some(SyntaxKind::FUNCTION_DEF) => ItemKind::Function,
        _ => ItemKind::Value,
    };
    Some(TopLevelDefinition {
        kind,
        name,
        name_range: target.range(),
    })
}

/// The name a top-level `setGeneric` binds, with its range inside the string: the only S4
/// registration that creates a bare-name binding (`setClass`/`setMethod` bind nothing).
fn set_generic_target(node: &SyntaxNode) -> Option<(String, TextRange)> {
    // `if (!isGeneric("f")) { ...; setGeneric("f", fun) }` makes the generic only when no
    // package made it first, so either way `f` is a function once the statement has run
    // (kernlab's `type`).
    if node.kind() == SyntaxKind::IF_EXPR {
        if node
            .children_with_tokens()
            .any(|element| element.kind() == SyntaxKind::ELSE_KW)
        {
            return None;
        }
        let body = node.children().nth(1)?;
        if body.kind() != SyntaxKind::BRACE_EXPR {
            return set_generic_target(&body);
        }
        return body
            .children()
            .find_map(|statement| set_generic_target(&statement));
    }
    let call = metadata::call_parts(node)?;
    if call.callee != "setGeneric" {
        return None;
    }
    let matched = match_r_arguments(
        s4::SET_GENERIC_FORMALS,
        call.arguments
            .iter()
            .map(|argument| argument.name.as_deref()),
        MatchMode::Partial,
    );
    let argument = matched.formal_at(s4::SET_GENERIC_FORMALS, "name", &call.arguments)?;
    argument.value.as_ref().and_then(s4::string_literal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ry_syntax_gate_reads_kinds_comments_and_names() {
        let cases = [
            ("f <- function(x) x + 1\nprint(f(2)) # done\n", false),
            ("x <- \"#: in a string\"\n", false),
            ("x <- 1L\n", false),
            ("#: (x: double) -> double\nf <- function(x) x\n", true),
            ("# typing: strict\nf <- function(x) x\n", true),
            ("f <- function(x: double) -> double x\n", true),
            ("n <- 3i64\n", true),
            ("p <- (x = 1, y = 2)\n", true),
            ("for (i in List.range(1, 3)) print(i)\n", true),
        ];
        for (text, expected) in cases {
            let root = syntax::parse(text).syntax_node();
            assert_eq!(has_ry_syntax(&root), expected, "{text:?}");
        }
    }

    #[test]
    fn match_r_arguments_follows_r_rules() {
        let formals = &["alpha", "along", "...", "after"];
        // Exact matches apply after `...`, unique partial matches only before `...`,
        // and positionals fill the remaining open slots before `...`.
        let matched = match_r_arguments(
            formals,
            [Some("after"), Some("alp"), None, Some("aft"), None],
            MatchMode::Partial,
        );
        assert_eq!(matched.error, None);
        assert_eq!(matched.formals, vec![Some(1), Some(2), None, Some(0)]);
        assert_eq!(
            matched.targets,
            vec![
                MatchedTarget::Formal(3),
                MatchedTarget::Formal(0),
                MatchedTarget::Formal(1),
                MatchedTarget::Dots,
                MatchedTarget::Dots,
            ]
        );

        // Exact match removes a formal from partial ambiguity (`alpha` exact lets `al` match `along`).
        let disambiguated = match_r_arguments(
            &["alpha", "along"],
            [Some("alpha"), Some("al")],
            MatchMode::Partial,
        );
        assert_eq!(disambiguated.error, None);
        assert_eq!(disambiguated.formals, vec![Some(0), Some(1)]);

        // Ambiguous partial match, duplicate formal, and overflow without `...` all report errors.
        assert_eq!(
            match_r_arguments(&["alpha", "along"], [Some("al")], MatchMode::Partial).error,
            Some(MatchError::AmbiguousPartial(0))
        );
        assert_eq!(
            match_r_arguments(
                &["alpha", "..."],
                [Some("alpha"), Some("alpha")],
                MatchMode::Partial,
            )
            .error,
            Some(MatchError::DuplicateFormal(0))
        );
        assert_eq!(
            match_r_arguments(
                &["alpha", "..."],
                [Some("a"), Some("al")],
                MatchMode::Partial,
            )
            .error,
            Some(MatchError::DuplicateFormal(0))
        );
        assert_eq!(
            match_r_arguments(&["alpha"], [None, None], MatchMode::Partial).error,
            Some(MatchError::UnusedArgument(1))
        );

        // Exact mode skips partial matching so truncated formal lists never bind ambiguous prefixes.
        let exact = match_r_arguments(
            &["input", "file", "text", "cmd"],
            [Some("fi")],
            MatchMode::Exact,
        );
        assert_eq!(exact.formals, vec![None, None, None, None]);
        assert_eq!(exact.targets, vec![MatchedTarget::Unmatched]);
        assert_eq!(exact.error, Some(MatchError::UnusedArgument(0)));
    }

    #[test]
    fn refusal_is_idempotent() {
        let db = RootDatabase::default();
        let integer = types::scalar(&db, types::Atomic::Integer);
        let check = check::ItemCheck {
            editor: None,
            errors: ThinVec::new(),
            strict_origins: ThinVec::new(),
            native_blockers: ThinVec::new(),
            scheme: Some(types::TypeScheme::monomorphic(integer)),
            masked_reads: Default::default(),
            column_misses: Default::default(),
            match_findings: ThinVec::new(),
            i64_literals: ThinVec::new(),
            checked_types: ThinVec::new(),
            function_fallback_reads: Default::default(),
            top_level_bindings: vec![(
                hir::Symbol::new("value"),
                types::TypeScheme::monomorphic(integer),
            )]
            .into(),
        };

        let once = refuse_check(&db, check);
        let twice = refuse_check(&db, once.clone());
        assert_eq!(once, twice, "re-pinning a pinned check must reproduce it");

        let unknown = types::TypeScheme::monomorphic(types::unknown(&db));
        assert_eq!(once.scheme.as_ref(), Some(&unknown));
        assert_eq!(
            once.top_level_bindings,
            thin_vec::thin_vec![(hir::Symbol::new("value"), unknown)]
        );
    }
}
