use crate::{
    client,
    input::TextInput,
    model::{Bookmark, LocalMarks, Preview, SearchHit, Session, SourceTab, Symbol},
    source::SourceDocument,
};
use anyhow::{Context as _, Result, bail, ensure};
use gpui::{
    App, Application, Bounds, Context, Div, Entity, FocusHandle, Focusable, FontWeight, KeyBinding,
    Menu, MenuItem, PathPromptOptions, ScrollStrategy, SharedString, Subscription, TitlebarOptions,
    UniformListScrollHandle, Window, WindowBounds, WindowOptions, actions, div, prelude::*, px,
    rgb, size, uniform_list,
};
use gpui_rsx::{rsx, rsx_fragment};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
};

mod analysis_view;
mod components;
mod diff_view;
mod explorer;
mod file_tree;
mod graph_view;
mod icons;
mod page_state;
#[cfg(test)]
mod rsx_compat_tests;
mod shell;
use components::{
    ActionButton, Badge, CodeText, DetailField, EmptyState, EvidencePanel, FileBadge, Icon,
    IconButton, PanelHeader, QueryToolbar, Section, StatCard, SymbolBadge, next_index,
};
use file_tree::FileTree;
use page_state::PageState;

const INK: u32 = 0x283345;
const MUTED: u32 = 0x8792a2;
const LINE: u32 = 0xe7ebf1;
const GREEN: u32 = 0x267b62;
const MINT: u32 = 0xe9f4ef;
const AMBER: u32 = 0x9b742b;

actions!(
    semweft_desktop,
    [
        Quit,
        Close,
        Refresh,
        OpenWorkspace,
        FindText,
        FindFile,
        FindSymbol,
        Back,
        Forward,
        ToggleBookmark,
        FocusLine,
        GoToLine
    ]
);

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Review,
    Overview,
    Symbols,
    Dependencies,
    Files,
    Search,
    Graph,
    Metrics,
    Bookmarks,
    Analysis,
    Explorer,
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Impacts,
    Changes,
    Gaps,
}

#[derive(Clone, PartialEq, Eq)]
struct QueryKey {
    query: String,
    workspace: PathBuf,
    review: String,
    snapshot: String,
}

impl QueryKey {
    fn current(desktop: &Desktop) -> Self {
        Self {
            query: desktop.search_text.clone(),
            workspace: desktop.data.workspace.clone(),
            review: desktop.data.review_key.clone(),
            snapshot: desktop.data.symbols.snapshot_id.clone(),
        }
    }

    fn matches(&self, desktop: &Desktop) -> bool {
        self.matches_input(
            &desktop.search_text,
            &desktop.data.workspace,
            &desktop.data.review_key,
            &desktop.data.symbols.snapshot_id,
        )
    }

    fn matches_input(&self, query: &str, workspace: &Path, review: &str, snapshot: &str) -> bool {
        self.query == query
            && self.workspace == workspace
            && self.review == review
            && self.snapshot == snapshot
    }
}

struct QueryCache<T> {
    key: QueryKey,
    value: Rc<T>,
}

struct OverviewModule {
    module: usize,
    symbols: Vec<usize>,
}

struct QueryTerms {
    words: Vec<String>,
}

impl QueryTerms {
    fn new(query: &str) -> Self {
        Self {
            words: query.split_whitespace().map(str::to_lowercase).collect(),
        }
    }

    fn matches(&self, value: &str) -> bool {
        let value = value.to_lowercase();
        self.words.iter().all(|word| value.contains(word))
    }

    fn matches_fields<'a>(&self, fields: impl IntoIterator<Item = &'a str>) -> bool {
        let fields = fields
            .into_iter()
            .map(str::to_lowercase)
            .collect::<Vec<_>>();
        self.words
            .iter()
            .all(|word| fields.iter().any(|field| field.contains(word)))
    }
}

fn review_source_location(
    tab: Tab,
    rows: &[crate::model::ImpactRow],
    changes: &[crate::model::Change],
    visible: &[usize],
    selected: usize,
    side: &str,
) -> Option<crate::model::Location> {
    if !visible.contains(&selected) {
        return None;
    }
    match tab {
        Tab::Impacts => rows
            .get(selected)?
            .on_side(side)
            .map(|relation| relation.location.clone()),
        Tab::Changes => {
            let change = changes.get(selected)?;
            let symbol = match side {
                "base" => change.base_symbol.as_ref(),
                "head" => change.head_symbol.as_ref(),
                _ => None,
            }?;
            Some(symbol.location.clone())
        }
        Tab::Gaps => None,
    }
}

#[derive(Clone)]
struct Launch {
    data: PathBuf,
    repository: PathBuf,
    check_ui: bool,
    keep_open: bool,
    workspace: Option<PathBuf>,
    example: bool,
    review_id: Option<String>,
}

impl Launch {
    fn discover() -> Result<Self> {
        let resources = std::env::current_exe()?
            .parent()
            .unwrap()
            .join("../Resources");
        let config: Value = fs::read(resources.join("config.json"))
            .ok()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or(Value::Null);
        let bundled = resources.join("config.json").is_file();
        let root = config["repository"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if bundled {
                    resources.clone()
                } else {
                    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
                }
            });
        let storage = if let Some(storage) = std::env::var_os("SEMWEFT_DESKTOP_DATA_DIR") {
            PathBuf::from(storage)
        } else if bundled {
            PathBuf::from(std::env::var_os("HOME").context("HOME is required")?)
                .join("Library/Application Support/Semweft")
        } else {
            root.join("target/desktop-preview")
        };
        let mut options = Self {
            repository: root.clone(),
            check_ui: false,
            keep_open: false,
            data: storage.join("data.json"),
            workspace: None,
            example: false,
            review_id: None,
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--check-ui" => options.check_ui = true,
                "--check-ui-keep-open" => {
                    options.check_ui = true;
                    options.keep_open = true;
                }
                "--review" => {
                    options.review_id = Some(args.next().context("--review requires a review id")?)
                }
                "--data" => {
                    options.data = PathBuf::from(args.next().context("--data requires a path")?)
                }
                "--workspace" => {
                    options.workspace = Some(
                        PathBuf::from(args.next().context("--workspace requires a directory")?)
                            .canonicalize()?,
                    )
                }
                _ if arg.starts_with("-psn_") => {}
                _ => bail!(
                    "Unknown argument: {arg}. Usage: semweft-desktop [--data preview.json] [--workspace directory]"
                ),
            }
        }
        if !options.data.exists() && options.workspace.is_none() {
            options.workspace = config["workspace"]
                .as_str()
                .map(PathBuf::from)
                .filter(|path| path.is_dir());
        }
        if bundled && !options.data.exists() && options.workspace.is_none() {
            let example = storage.join("example-workspace");
            if !example.is_dir() {
                copy_example(&resources.join("example-workspace"), &example)?;
            }
            options.workspace = Some(example);
            options.example = true;
        }
        if let Some(parent) = options.data.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(options)
    }
}

fn copy_example(source: &std::path::Path, destination: &std::path::Path) -> Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_example(&entry.path(), &destination.join(entry.file_name()))?;
        } else if kind.is_file() {
            fs::copy(entry.path(), destination.join(entry.file_name()))?;
        }
    }
    Ok(())
}

struct Desktop {
    launch: Launch,
    data: Preview,
    rows: Vec<crate::model::ImpactRow>,
    marks: LocalMarks,
    page: Page,
    tab: Tab,
    selected: usize,
    scope: usize,
    unread: bool,
    side: &'static str,
    busy: bool,
    message: String,
    focus: FocusHandle,
    query: Entity<TextInput>,
    _query_subscription: Subscription,
    search_text: String,
    search_hits: Vec<SearchHit>,
    search_total: usize,
    symbol_filter: RefCell<Option<QueryCache<Vec<usize>>>>,
    overview_modules: RefCell<Option<QueryCache<Vec<OverviewModule>>>>,
    file_tree: FileTree,
    collapsed_folders: BTreeSet<String>,
    file_scroll: UniformListScrollHandle,
    symbol_scroll: UniformListScrollHandle,
    outline_visible: bool,
    source_file: String,
    source_line: usize,
    source_lines: Vec<String>,
    source_code: SourceDocument,
    definition: source_view::DefinitionState,
    line_query: Entity<TextInput>,
    source_scroll: UniformListScrollHandle,
    history: Vec<SourceTab>,
    history_position: usize,
    session: Session,
    navigation: PageState<client::Navigation>,
    navigation_symbol: String,
    references: bool,
    direction: usize,
    graph_depth: usize,
    matrix_offset: usize,
    matrix_col_offset: usize,
    client: client::Client,
    refresh_cancel: client::Cancellation,
    graph_view: graph_view::GraphView,
    source_side: String,
    navigation_side: String,
    analysis: analysis_view::AnalysisState,
    workspaces: Vec<PathBuf>,
    pane_drag: Option<(bool, f32, f32)>,
    diff_view: diff_view::DiffView,
    review_note: Entity<TextInput>,
    source_note: Entity<TextInput>,
    explorer: explorer::Explorer,
    explore_from: Entity<TextInput>,
    explore_to: Entity<TextInput>,
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.refresh_cancel.cancel();
        self.navigation.cancellation.cancel();
        self.definition.page.cancellation.cancel();
        self.analysis.page.cancellation.cancel();
        self.explorer.page.cancellation.cancel();
    }
}

fn muted(value: impl Into<SharedString>) -> Div {
    rsx! { <div text_color={rgb(MUTED)} text_size={px(12.)}>{value.into()}</div> }
}
fn heading(value: impl Into<SharedString>) -> Div {
    rsx! { <div font_weight={FontWeight::SEMIBOLD}>{value.into()}</div> }
}

impl Desktop {
    fn new(mut launch: Launch, data: Preview, cx: &mut Context<Self>) -> Self {
        if launch.workspace.is_none() && !data.example {
            launch.workspace = Some(data.workspace.clone());
        }
        let marks = LocalMarks::load(
            &LocalMarks::path(&launch.data, &data.review_key),
            &data.review_key,
        );
        let rows = data.rows();
        let source_file = data.sources.keys().next().cloned().unwrap_or_default();
        let file_tree = FileTree::new(data.sources.keys().cloned());
        let mut collapsed_folders = file_tree.directories();
        FileTree::reveal(&source_file, &mut collapsed_folders);
        let source_lines = data
            .sources
            .get(&source_file)
            .map(|s| s.lines().map(str::to_owned).collect())
            .unwrap_or_default();
        let source_code = SourceDocument::new(
            &source_file,
            data.sources
                .get(&source_file)
                .map(String::as_str)
                .unwrap_or_default(),
        );
        let mut session = Session::load(&launch.data, &data.workspace);
        session
            .tabs
            .retain(|tab| data.sources_on(&tab.side).contains_key(&tab.file));
        let query = cx.new(|cx| TextInput::new("搜索文件、符号或源码…", cx));
        let review_note = cx.new(|cx| TextInput::new("审阅备注（可选）", cx));
        let source_note = cx.new(|cx| TextInput::new("为选中行添加批注…", cx));
        let explore_from = cx.new(|cx| TextInput::new("符号、Trait、查询关键词或路径起点…", cx));
        let explore_to = cx.new(|cx| TextInput::new("路径终点…", cx));
        let line_query =
            cx.new(|cx| TextInput::new("行号", cx).with_key_context("SemweftInput SemweftLine"));
        let subscription = cx.observe(&query, |this, query, cx| {
            let value = query.read(cx).value().to_owned();
            if value != this.search_text {
                this.search_text = value;
                (this.search_hits, this.search_total) = this.data.text_search(&this.search_text);
                cx.notify();
            }
        });
        let history = vec![SourceTab {
            file: source_file.clone(),
            line: 1,
            side: "head".into(),
        }];
        let client = client::Client::new(&launch.repository, &data.workspace);
        let restored = session
            .active
            .clone()
            .filter(|tab| data.sources_on(&tab.side).contains_key(&tab.file));
        let outline_visible = session.outline_visible.unwrap_or(true);
        let mut workspaces: Vec<PathBuf> = fs::read(launch.data.with_file_name("workspaces.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        workspaces.retain(|path| path.is_dir());
        if !workspaces.contains(&data.workspace) {
            workspaces.push(data.workspace.clone());
        }
        let mut desktop = Self {
            launch,
            data,
            rows,
            marks,
            page: Page::Files,
            tab: Tab::Impacts,
            selected: 0,
            scope: 0,
            unread: false,
            side: "head",
            busy: false,
            message: String::new(),
            focus: cx.focus_handle(),
            query,
            _query_subscription: subscription,
            search_text: String::new(),
            search_hits: vec![],
            search_total: 0,
            symbol_filter: RefCell::default(),
            overview_modules: RefCell::default(),
            file_tree,
            collapsed_folders,
            file_scroll: UniformListScrollHandle::new(),
            symbol_scroll: UniformListScrollHandle::new(),
            outline_visible,
            source_file,
            source_line: 1,
            source_lines,
            source_code,
            definition: source_view::DefinitionState::default(),
            line_query,
            source_scroll: UniformListScrollHandle::new(),
            history,
            history_position: 0,
            session,
            navigation: PageState::default(),
            navigation_symbol: String::new(),
            references: false,
            direction: 0,
            graph_depth: 2,
            matrix_offset: 0,
            matrix_col_offset: 0,
            client,
            refresh_cancel: client::Cancellation::default(),
            graph_view: graph_view::GraphView::default(),
            source_side: "head".into(),
            navigation_side: "head".into(),
            analysis: analysis_view::AnalysisState::default(),
            workspaces,
            pane_drag: None,
            diff_view: diff_view::DiffView::default(),
            source_note,
            explorer: explorer::Explorer::default(),
            explore_from,
            explore_to,
            review_note,
        };
        let saved_history = desktop.session.history.clone();
        let saved_position = desktop.session.history_position;
        if let Some(tab) = restored {
            desktop.open_side(tab.file, tab.line, &tab.side, false, cx);
        } else if !desktop.source_file.is_empty() {
            desktop.open_location(desktop.source_file.clone(), 1, false, cx);
        }
        if !saved_history.is_empty() {
            desktop.history = saved_history
                .into_iter()
                .filter(|tab| desktop.data.sources_on(&tab.side).contains_key(&tab.file))
                .collect();
            desktop.history_position = saved_position.min(desktop.history.len().saturating_sub(1));
        }
        desktop
    }

    fn change_page(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        self.selected = 0;
        self.side = "head";
        cx.notify();
    }

    fn refresh(&mut self, workspace: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.explorer.reset();
        self.navigation.invalidate();
        self.analysis.page.invalidate();
        self.invalidate_definition();
        self.refresh_cancel.cancel();
        self.refresh_cancel = client::Cancellation::default();
        let cancellation = self.refresh_cancel.clone();
        self.message = "正在捕获工作区与分析证据…".into();
        let options = self.launch.clone();
        let requested = workspace.or_else(|| Some(self.data.workspace.clone()));
        let next_workspace = requested.clone();
        let client = client::Client::new(&options.repository, requested.as_deref().unwrap());
        let captured_client = client.clone();
        cx.spawn(async move |this, cx| {
            loop {
                gpui::Timer::after(std::time::Duration::from_millis(150)).await;
                if !this
                    .update(cx, |this, cx| {
                        cx.notify();
                        this.busy
                    })
                    .unwrap_or(false)
                {
                    break;
                }
            }
        })
        .detach();
        let example = self.data.example && requested.as_ref() == Some(&self.data.workspace);
        let task = cx.background_executor().spawn(async move {
            let destination = options.data.with_extension("next.json");
            let data = captured_client.capture(example, &cancellation)?;
            cancellation.check()?;
            fs::write(&destination, serde_json::to_vec(&data.raw)?)?;
            cancellation.check()?;
            fs::rename(destination, &options.data)?;
            Ok::<_, anyhow::Error>(data)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(data) => {
                        this.client = client;
                        this.launch.workspace = next_workspace;
                        this.rows = data.rows();
                        this.marks = LocalMarks::load(
                            &LocalMarks::path(&this.launch.data, &data.review_key),
                            &data.review_key,
                        );
                        let same_workspace = this.data.workspace == data.workspace;
                        this.session = Session::load(&this.launch.data, &data.workspace);
                        this.file_tree = FileTree::new(data.sources.keys().cloned());
                        if !same_workspace {
                            this.collapsed_folders = this.file_tree.directories();
                        }
                        this.data = data;
                        if !this.workspaces.contains(&this.data.workspace) {
                            this.workspaces.push(this.data.workspace.clone());
                        }
                        if let Err(error) = fs::write(
                            this.launch.data.with_file_name("workspaces.json"),
                            serde_json::to_vec(&this.workspaces).unwrap_or_default(),
                        ) {
                            this.message = format!("工作区列表保存失败：{error}");
                        }
                        this.analysis.reset();
                        let previous_side = this.source_side.clone();
                        this.source_side.clear();
                        this.source_lines.clear();
                        this.navigation.reset();
                        this.navigation_symbol.clear();
                        this.matrix_offset = 0;
                        this.matrix_col_offset = 0;
                        this.session
                            .tabs
                            .retain(|tab| this.data.sources_on(&tab.side).contains_key(&tab.file));
                        this.outline_visible = this.session.outline_visible.unwrap_or(true);
                        let current = SourceTab {
                            file: this.source_file.clone(),
                            line: this.source_line,
                            side: previous_side,
                        };
                        let restored = if same_workspace
                            && this
                                .data
                                .sources_on(&current.side)
                                .contains_key(&current.file)
                        {
                            Some(current)
                        } else {
                            this.session.active.clone().filter(|tab| {
                                this.data.sources_on(&tab.side).contains_key(&tab.file)
                            })
                        };
                        let restored = restored.unwrap_or_else(|| SourceTab {
                            file: this.data.sources.keys().next().cloned().unwrap_or_default(),
                            line: 1,
                            side: "head".into(),
                        });
                        this.history = this
                            .session
                            .history
                            .iter()
                            .filter(|tab| this.data.sources_on(&tab.side).contains_key(&tab.file))
                            .cloned()
                            .collect();
                        this.history_position = this
                            .session
                            .history_position
                            .min(this.history.len().saturating_sub(1));
                        this.source_lines.clear();
                        this.source_file.clear();
                        this.source_code = SourceDocument::default();
                        this.diff_view = diff_view::DiffView::default();
                        this.invalidate_definition();
                        if restored.file.is_empty() {
                            this.session.active = None;
                            let _ = this.session.save(&this.launch.data);
                        } else {
                            this.open_side(restored.file, restored.line, &restored.side, true, cx);
                        }
                        (this.search_hits, this.search_total) =
                            this.data.text_search(&this.search_text);
                        this.selected = 0;
                        this.message = "已捕获新的固定视图".into();
                    }
                    Err(error) => this.message = format!("刷新未完成，保留原视图：{error:#}"),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn open_workspace(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择 Rust / Go / TS-JS 项目".into()),
        });
        cx.spawn(async move |this, cx| match prompt.await {
            Ok(Ok(Some(paths))) => {
                if let Some(path) = paths.into_iter().next() {
                    let _ = this.update(cx, |this, cx| this.refresh(Some(path), cx));
                }
            }
            Ok(Err(error)) => {
                let _ = this.update(cx, |this, cx| {
                    this.message = error.to_string();
                    cx.notify();
                });
            }
            _ => {}
        })
        .detach();
    }

    fn export(&self, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_new_path(&self.data.workspace, Some("semweft-review.json"));
        let report = json!({
            "type": "semweft_local_preview_review", "schema_version": "0.1",
            "review_key": self.data.review_key, "snapshots": self.data.impact.snapshots,
            "local_marks": self.marks, "captured_view": self.data.raw,
            "scope": "Local preview marks only; no Agent submission or approval."
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(path))) = prompt.await {
                let result = serde_json::to_vec_pretty(&report)
                    .map_err(anyhow::Error::from)
                    .and_then(|bytes| fs::write(path, bytes).map_err(anyhow::Error::from));
                let _ = this.update(cx, |this, cx| {
                    this.message = match result {
                        Ok(()) => "已导出快照证据与本地标记".into(),
                        Err(e) => format!("导出失败：{e}"),
                    };
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn mark(&mut self, decision: &str, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        let previous = self.marks.clone();
        if self
            .marks
            .decisions
            .get(&row.key)
            .is_some_and(|d| d == decision)
        {
            self.marks.decisions.remove(&row.key);
        } else {
            self.marks
                .decisions
                .insert(row.key.clone(), decision.to_owned());
        }
        match self
            .marks
            .save(&LocalMarks::path(&self.launch.data, &self.data.review_key))
        {
            Ok(()) => self.message = "本地标记已保存 · 候选关系的确定性保持原值".into(),
            Err(error) => {
                self.marks = previous;
                self.message = format!("保存失败：{error}");
            }
        }
        cx.notify();
    }

    fn metrics(&self) -> gpui::AnyElement {
        let values = [
            ("变更符号", self.data.impact.changes.len(), "Base → Head"),
            ("影响关联", self.rows.len(), "合并两侧相同符号关联"),
            ("涉及文件", self.data.affected_files(), "候选影响分布"),
            ("本地已阅", self.marks.decisions.len(), "仅当前快照"),
        ];
        rsx! {
            <div class="flex gap-3 mb-4 flex-shrink-0">
                {for (label, value, note) in values {
                    <StatCard label={label} value={value} note={SharedString::from(note)} />
                }}
            </div>
        }
        .into_any_element()
    }

    fn notice(&self, cx: &Context<Self>) -> gpui::AnyElement {
        rsx! {
            <div class="flex items-center gap-3 p-3 mb-4 rounded-md bg-[#fbf7ec] border flex-shrink-0" border_color={rgb(0xeee4ca)}>
                <div text_color={rgb(AMBER)} text_size={px(18.)}>{"ⓘ"}</div>
                <div class="flex-1">
                    <div class="font-semibold" text_size={px(11.)} text_color={rgb(AMBER)}>
                        {if self.data.impact_error.is_some() { "未建立 Git 双侧比较 · 当前为符号影响" } else if self.data.symbols.epochs["semantic"].as_u64().unwrap_or(0) > 0 { "已捕获语义视图 · 仍需核查候选关系与缺口" } else { "L1 候选视图 · 语义分析尚未运行" }}
                    </div>
                    <div base={muted("名称匹配产生候选；词法绑定、宏展开及外部消费者需进一步核查。")} class="mt-1" text_size={px(10.)} />
                </div>
                <button id="show-gaps" class="cursor-pointer rounded-md px-1" text_size={px(11.)} text_color={rgb(AMBER)}
                    focusable tabIndex={0} focusClass="bg-[#eee4ca]"
                    onClick={cx.listener(|this, _, _, cx| { this.page = Page::Review; this.tab = Tab::Gaps; this.selected = 0; cx.notify(); })}>
                    {"查看缺口  →"}
                </button>
            </div>
        }.into_any_element()
    }

    fn tabs(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let tabs = [
            (Tab::Impacts, "影响范围", self.rows.len()),
            (Tab::Changes, "变更符号", self.data.impact.changes.len()),
            (Tab::Gaps, "分析缺口", self.data.gaps().len()),
        ];
        rsx! {
            <div class="flex items-center justify-between mb-3 p-3 border rounded-xl bg-white flex-shrink-0" border_color={rgb(LINE)}>
                <div id="review-tab-strip" class="flex gap-1"
                    onKeyDown={cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                        if event.keystroke.modifiers.modified() { return; }
                        let tabs = [Tab::Impacts, Tab::Changes, Tab::Gaps];
                        let current = tabs.iter().position(|tab| *tab == this.tab);
                        if let Some(index) = next_index(current, tabs.len(), &event.keystroke.key) {
                            this.tab = tabs[index]; this.selected = 0;
                            cx.stop_propagation(); cx.notify();
                        }
                    })}>
                    {for (tab, title, count) in tabs {
                        <ActionButton id={SharedString::from(title)} activeIf={self.tab == tab}
                            onClick={cx.listener(move |this, _, _, cx| { this.tab = tab; this.selected = 0; cx.notify(); })}>
                            {format!("{title}  {count}")}
                        </ActionButton>
                    }}
                </div>
                <div class="flex gap-2">
                    {...(self.tab != Tab::Gaps).then(||
                        rsx! { <ActionButton id="scope" activeIf={self.scope > 0} onClick={cx.listener(|this, _, _, cx| { this.scope = (this.scope + 1) % 3; cx.notify(); })}>{["全部代码", "生产代码", "测试代码"][self.scope]}</ActionButton> }
                    )}
                    {...(self.tab == Tab::Impacts).then(||
                        rsx! { <ActionButton id="unread" activeIf={self.unread} onClick={cx.listener(|this, _, _, cx| { this.unread = !this.unread; cx.notify(); })}>{"仅未阅"}</ActionButton> }
                    )}
                </div>
            </div>
        }.into_any_element()
    }

    fn scope_matches(&self, scope: &str) -> bool {
        match self.scope {
            1 => scope == "production",
            2 => scope == "test",
            _ => true,
        }
    }

    fn review_visible_indices(&self) -> Vec<usize> {
        match self.tab {
            Tab::Impacts => self
                .rows
                .iter()
                .enumerate()
                .filter(|(_, row)| {
                    self.scope_matches(&row.preferred().scope)
                        && (!self.unread || !self.marks.decisions.contains_key(&row.key))
                })
                .map(|(index, _)| index)
                .collect(),
            Tab::Changes => self
                .data
                .impact
                .changes
                .iter()
                .enumerate()
                .filter(|(_, change)| {
                    change
                        .symbol()
                        .is_some_and(|symbol| self.scope_matches(&symbol.scope))
                })
                .map(|(index, _)| index)
                .collect(),
            Tab::Gaps => Vec::new(),
        }
    }

    fn move_review_selection(&mut self, key: &str) -> bool {
        let visible = self.review_visible_indices();
        let current = visible.iter().position(|index| *index == self.selected);
        let Some(position) = next_index(current, visible.len(), key) else {
            return false;
        };
        self.selected = visible[position];
        true
    }

    fn open_review_selection(&mut self, cx: &mut Context<Self>) {
        let location = review_source_location(
            self.tab,
            &self.rows,
            &self.data.impact.changes,
            &self.review_visible_indices(),
            self.selected,
            self.side,
        );
        let Some(location) = location else {
            self.message = "所选条目在当前筛选和源码侧没有可打开的位置".into();
            return;
        };
        if self.data.verify_location_on(&location, self.side).is_err() {
            self.message = "条目位置与当前捕获源码不一致".into();
            return;
        }
        self.open_side(location.file.clone(), location.line, self.side, true, cx);
        self.page = Page::Files;
    }

    fn handle_review_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        if key == "enter" {
            self.open_review_selection(cx);
            return true;
        }
        self.move_review_selection(key)
    }

    fn review_list(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let items = match self.tab {
            Tab::Impacts => {
                let rows = self.rows.iter().enumerate().filter_map(|(index, row)| {
                    let r = row.preferred();
                    if !self.scope_matches(&r.scope)
                        || (self.unread && self.marks.decisions.contains_key(&row.key))
                    {
                        return None;
                    }
                    let source = r
                        .evidence
                        .first()
                        .and_then(|e| e["source"].as_str())
                        .unwrap_or("—");
                    let status = match self.marks.decisions.get(&row.key).map(String::as_str) {
                        Some("follow") => "需要跟进",
                        Some("dismiss") => "暂不关注",
                        _ if r.depth == 1 => "直接关联",
                        _ => "间接关联",
                    };
                    Some((index, r, source, status))
                });
                rsx_fragment! {
                    <>
                        {for (index, r, source, status) in rows {
                            <div key={index} class="px-4 py-4 border-b cursor-pointer flex items-center gap-3" border_color={rgb(LINE)}
                                bg={rgb(if index == self.selected { 0xeef6f1 } else { 0xffffff })} hoverClass="bg-[#f3f6fa]"
                                focusable tabIndex={0} focusClass="bg-[#dcebe4]"
                                onClick={cx.listener(move |this, _, _, cx| { this.selected = index; this.side = "head"; cx.notify(); })}>
                                <div class="rounded-md w-[30px] h-[32px] flex items-center justify-center" text_size={px(16.)} text_color={rgb(GREEN)} bg={rgb(MINT)}>{"ƒ"}</div>
                                <div class="flex-1 min-w-0">
                                    <div class="font-semibold truncate" text_size={px(12.)}>{r.from_name.clone()}</div>
                                    <div base={muted(format!("{}:{}  →  {}", r.location.file, r.location.line, r.to_name))} class="mt-2 truncate" text_size={px(10.)} />
                                </div>
                                <div class="flex flex-col items-end gap-2">
                                    <div class="flex gap-1">
                                        <Badge label={source.to_owned()} color={MUTED} background={0xf1f3f6u32} />
                                        <Badge label={if r.certainty == "definite" { "已解析" } else { "候选" }} color={AMBER} background={0xf8f0dbu32} />
                                    </div>
                                    <div base={muted(format!("{status} · {} 层", r.depth))} text_size={px(10.)} />
                                </div>
                            </div>
                        }}
                    </>
                }
            }
            Tab::Changes => {
                let symbols = self
                    .data
                    .impact
                    .changes
                    .iter()
                    .enumerate()
                    .filter_map(|(index, change)| {
                        change.symbol().map(|symbol| (index, symbol, &change.kind))
                    })
                    .filter(|(_, symbol, _)| self.scope_matches(&symbol.scope));
                rsx_fragment! {
                    <>
                        {for (index, symbol, kind) in symbols {
                            <div key={index} class="p-4 border-b cursor-pointer" border_color={rgb(LINE)}
                                bg={rgb(if index == self.selected { 0xeef6f1 } else { 0xffffff })} hoverClass="bg-[#f3f6fa]"
                                focusable tabIndex={0} focusClass="bg-[#dcebe4]"
                                onClick={cx.listener(move |this, _, _, cx| { this.selected = index; cx.notify(); })}>
                                <div class="font-semibold truncate" text_size={px(12.)}>{symbol.qualified_name.clone()}</div>
                                <div base={muted(format!("{}:{} · {}", symbol.location.file, symbol.location.line, kind))} class="mt-2" />
                            </div>
                        }}
                    </>
                }
            }
            Tab::Gaps => {
                let mut kinds = std::collections::BTreeMap::<String, usize>::new();
                for gap in self.data.gaps() {
                    *kinds
                        .entry(gap["kind"].as_str().unwrap_or("unknown").to_owned())
                        .or_default() += 1;
                }
                rsx_fragment! {
                    <>
                        {for (kind, count) in kinds {
                            <div class="p-4 border-b" border_color={rgb(LINE)}>
                                <div class="flex gap-2">
                                    <div base={heading(gap_description(&kind).0)} text_size={px(12.)} /><Badge label={count.to_string()} color={AMBER} background={0xfbf7ecu32} />
                                </div>
                                <div base={muted(gap_description(&kind).1)} class="mt-3" /><div base={muted(kind)} class="mt-3" text_size={px(10.)} />
                            </div>
                        }}
                    </>
                }
            }
        };
        let count = items.len();
        rsx! {
            <div class="flex-1 min-w-0 flex flex-col min-h-0">
                <PanelHeader title="符号与关联路径"><span text_size={px(10.)} text_color={rgb(MUTED)}>{"↑↓ 选择 · Enter 打开"}</span></PanelHeader>
                <div id="review-scroll" class="overflow-y-scroll flex-1 min-h-0"
                    focusable tabIndex={0}
                    onKeyDown={cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                        if !event.keystroke.modifiers.modified() && this.handle_review_key(&event.keystroke.key, cx) {
                            cx.stop_propagation(); cx.notify();
                        }
                    })}
                    when={(count == 0, |list| list.child(rsx! { <EmptyState label="当前筛选没有匹配条目" /> }))}>
                    {for item in items { {item} }}
                </div>
                <div class="px-4 py-3 border-t" border_color={rgb(LINE)}>
                    <div base={muted(format!("展示 {count} 项 · 固定输入视图"))} text_size={px(10.)} />
                </div>
            </div>
        }.into_any_element()
    }

    fn side_switcher(&self, cx: &Context<Self>) -> gpui::AnyElement {
        rsx! {
            <div class="flex gap-1">
                {for side in ["base", "head"] {
                    <ActionButton id={SharedString::from(side)} compact activeIf={self.side == side}
                        onClick={cx.listener(move |this, _, _, cx| { this.side = side; cx.notify(); })}>
                        {side.to_uppercase()}
                    </ActionButton>
                }}
            </div>
        }.into_any_element()
    }

    fn code(&self, file: &str, line: usize, cx: &Context<Self>) -> gpui::AnyElement {
        let side = if self.page == Page::Symbols {
            "head"
        } else {
            self.side
        };
        let lines = self.data.snippet(file, line, side);
        rsx! {
            <div class="mt-5">
                <div class="flex items-center justify-between mb-3">
                    {muted("捕获的源码")}
                    {if self.page == Page::Symbols { rsx! { <Badge label={"HEAD"} color={GREEN} background={MINT} /> }.into_any_element() } else { self.side_switcher(cx) }}
                </div>
                <div id="source-scroll" class="overflow-x-scroll rounded-md bg-[#f7f9fb] border py-2" border_color={rgb(LINE)}
                    when={(lines.is_empty(), |code| code.child(rsx! { <EmptyState label="此侧没有捕获的源码" /> }))}>
                    {for (number, content) in &lines {
                        <div class="flex gap-3 px-3 py-1 whitespace-nowrap" font_family="Menlo" text_size={px(10.)}
                            bg={rgb(if *number == line { 0xe6efe9 } else { 0xf7f9fb })}>
                            <div class="w-[22px] flex-shrink-0" text_color={rgb(0x9aa6af)}>{number.to_string()}</div>
                            <div text_color={rgb(0x425b6a)}>{content.clone()}</div>
                        </div>
                    }}
                </div>
                <div base={muted(format!("{file} · {}", side.to_uppercase()))} class="mt-2" text_size={px(10.)} />
            </div>
        }.into_any_element()
    }

    fn symbol_details(&self, symbol: &Symbol, side: &str, cx: &Context<Self>) -> gpui::AnyElement {
        let side = side.to_owned();
        let navigable = !self.data.symbols_on(&side).snapshot_id.is_empty();
        rsx! {
            <div class="p-4">
                <div class="flex items-start gap-3 mb-4"><SymbolBadge kind={symbol.kind.clone()} /><div class="font-semibold min-w-0" text_size={px(15.)}>{symbol.qualified_name.clone()}</div></div>
                <div base={muted(format!("{}:{}", symbol.location.file, symbol.location.line))} class="mt-2" />
                <div class="bg-[#f6f8fa] p-3 rounded-md mt-5" font_family="Menlo" text_size={px(11.)}>{symbol.signature.clone()}</div>
                <div base={muted(symbol.docs.clone().unwrap_or_default())} class="mt-3" />
                <DetailField name={"类型"} value={symbol.kind.clone()} /><DetailField name={"可见性"} value={symbol.visibility.clone()} />
                <DetailField name={"作用域"} value={symbol.scope.clone()} />
                <div base={muted(format!("ID {}…", symbol.symbol_id.chars().take(22).collect::<String>()))} text_size={px(10.)} />
                <div class="flex gap-2 mt-4 flex-wrap">
                    <ActionButton id="symbol-source" disabledIf={!navigable} onClick={cx.listener({ let symbol = symbol.clone(); let side = side.clone(); move |this, _, _, cx| {
                        if this.data.verify_location_on(&symbol.location, &side).is_ok() {
                            this.open_side(symbol.location.file.clone(), symbol.location.line, &side, true, cx);
                            this.page = Page::Files;
                        }
                    }})}>{"打开源码"}</ActionButton>
                    <ActionButton id="symbol-calls" active disabledIf={!navigable} onClick={cx.listener({ let symbol = symbol.clone(); let side = side.clone(); move |this, _, _, cx| {
                        this.load_side_navigation(symbol.symbol_id.clone(), false, side.clone(), cx);
                    }})}>{"调用图"}</ActionButton>
                    <ActionButton id="symbol-refs" disabledIf={!navigable} onClick={cx.listener({ let symbol = symbol.clone(); let side = side.clone(); move |this, _, _, cx| {
                        this.load_side_navigation(symbol.symbol_id.clone(), true, side.clone(), cx);
                    }})}>{"引用"}</ActionButton>
                </div>
                {self.code(&symbol.location.file, symbol.location.line, cx)}
            </div>
        }.into_any_element()
    }

    fn inspector(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let body = match self.tab {
            Tab::Gaps => rsx! {
                <div class="p-5">
                    <div class="font-semibold" text_size={px(15.)}>{"证据是线索，判断属于你。"}</div>
                    <div base={muted("candidate 表示待核查的候选关系，来源等级与确定性分别展示。")} class="mt-4" />
                    <div base={muted("宏展开、动态分派和仓库外消费者均不能据此判定完整。规则核验尚未执行。")} class="mt-4" />
                    <div base={muted("需要更多确定性时，可在 CLI 显式授权并运行语义索引。")} class="mt-4" />
                </div>
            }.into_any_element(),
            Tab::Changes => self.data.impact.changes.get(self.selected)
                .filter(|change| change.symbol().is_some_and(|symbol| self.scope_matches(&symbol.scope)))
                .and_then(|change| if self.side == "base" { change.base_symbol.as_ref() } else { change.head_symbol.as_ref() })
                .map(|symbol| self.symbol_details(symbol, self.side, cx))
                .unwrap_or_else(|| rsx! {
                    <div class="p-4">{self.side_switcher(cx)}<div base={muted("此侧不存在该符号")} class="mt-4" /></div>
                }.into_any_element()),
            Tab::Impacts => if let Some(row) = self.rows.get(self.selected).filter(|row| self.scope_matches(&row.preferred().scope) && (!self.unread || !self.marks.decisions.contains_key(&row.key))) {
                if let Some(r) = row.on_side(self.side) {
                    let source = r.evidence.iter().filter_map(|e| e["source"].as_str()).collect::<Vec<_>>().join(" / ");
                    let decision = self.marks.decisions.get(&row.key).map(String::as_str);
                    rsx! {
                        <div class="p-4">
                            <div class="font-semibold" text_size={px(15.)}>{r.from_name.clone()}</div>
                            <div base={muted(format!("{}:{}:{}", r.location.file, r.location.line, r.location.column))} class="mt-2" />
                            <div base={muted("关联路径")} class="mt-5" />
                            <div class="p-3 mt-2 rounded-md border bg-[#f4f8f5]" text_size={px(12.)} border_color={rgb(0xd7e6dc)}>{self.data.route(r)}</div>
                            <div base={muted("沿索引关系可到达变更符号，仍需核查真实绑定与行为。")} class="mt-3" />
                            <div class="mt-4 border-t border-b" border_color={rgb(LINE)}>
                                <DetailField name={"来源"} value={source} /><DetailField name={"确定性"} value={r.certainty.clone()} />
                                <DetailField name={"新鲜度"} value={r.freshness.clone()} /><DetailField name={"作用域"} value={r.scope.clone()} />
                            </div>
                            {self.code(&r.location.file, r.location.line, cx)}
                            <div base={muted("本地审阅")} class="mt-6" />
                            <div class="flex gap-2 mt-3">
                                <ActionButton id="follow" activeIf={decision == Some("follow")} onClick={cx.listener(|this, _, _, cx| this.mark("follow", cx))}>{"✓  需要跟进"}</ActionButton>
                                <ActionButton id="dismiss" activeIf={decision == Some("dismiss")} onClick={cx.listener(|this, _, _, cx| this.mark("dismiss", cx))}>{"暂不关注"}</ActionButton>
                            </div>
                            <div base={muted("仅保存在本机，标记不会改变候选确定性。")} class="mt-3" text_size={px(10.)} />
                        </div>
                    }.into_any_element()
                } else { rsx! {
                    <div class="p-4">{self.side_switcher(cx)}<div base={muted("此侧未捕获该关联，未复用另一侧坐标。")} class="mt-4" /></div>
                }.into_any_element() }
            } else { rsx! { <div class="p-5">{muted("选择左侧条目查看证据")}</div> }.into_any_element() },
        };
        rsx! {
            <div class="w-[352px] flex-shrink-0 border-l flex flex-col min-h-0 bg-[#fcfcfe]" border_color={rgb(LINE)}>
                <PanelHeader title="证据详情" />
                <div id="inspector-scroll" class="flex-1 min-h-0 overflow-y-scroll">{body}</div>
            </div>
        }.into_any_element()
    }

    fn review(&self, cx: &Context<Self>) -> gpui::AnyElement {
        rsx! {
            <div class="flex flex-col flex-1 min-h-0">
                {self.metrics()}{self.notice(cx)}{self.tabs(cx)}
                <div class="flex flex-1 min-h-0 border rounded-xl overflow-hidden bg-white" border_color={rgb(LINE)}>
                    {self.review_list(cx)}{self.inspector(cx)}
                </div>
            </div>
        }.into_any_element()
    }

    fn overview_modules(&self) -> Rc<Vec<OverviewModule>> {
        if let Some(cached) = self.overview_modules.borrow().as_ref()
            && cached.key.matches(self)
        {
            return cached.value.clone();
        }
        let terms = QueryTerms::new(&self.search_text);
        let mut by_file = std::collections::BTreeMap::<&str, Vec<usize>>::new();
        for (index, symbol) in self.data.symbols.symbols.iter().enumerate() {
            let indices = by_file.entry(&symbol.location.file).or_default();
            if indices.len() < 4 {
                indices.push(index);
            }
        }
        let modules = self
            .data
            .map
            .modules
            .iter()
            .enumerate()
            .filter(|(_, module)| terms.matches(&module.path))
            .map(|(module, definition)| OverviewModule {
                module,
                symbols: by_file
                    .get(definition.path.as_str())
                    .cloned()
                    .unwrap_or_default(),
            })
            .collect::<Vec<_>>();
        let value = Rc::new(modules);
        *self.overview_modules.borrow_mut() = Some(QueryCache {
            key: QueryKey::current(self),
            value: value.clone(),
        });
        value
    }

    fn overview(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let modules = self.overview_modules();
        rsx! {
            <div id="overview-scroll" class="overflow-y-scroll flex-1 min-h-0">
                <div class="p-5 rounded-xl bg-white border mb-4" border_color={rgb(LINE)}>
                    <div class="flex items-center justify-between gap-4">
                        <div class="flex items-center gap-4 min-w-0">
                            <div class="w-[46px] h-[46px] rounded-xl bg-[#eaf3ee] flex items-center justify-center"><Icon name="folder-open" color={GREEN} size={24u32} /></div>
                            <div class="min-w-0"><div class="font-semibold truncate" text_size={px(19.)}>{self.data.name.clone()}</div><div base={muted(self.data.workspace.to_string_lossy().into_owned())} class="mt-2 truncate" text_size={px(11.)} /></div>
                        </div>
                        <Badge label={self.data.branch.clone().unwrap_or_else(|| "本地项目".into())} />
                    </div>
                </div>
                <div class="flex gap-3 mb-5">
                    <StatCard label="源文件" value={self.data.sources.len()} />
                    <StatCard label="已捕获符号" value={self.data.symbols.symbols.len()} />
                    <StatCard label="模块" value={self.data.module_map.modules.len()} />
                    <StatCard label="变更符号" value={self.data.impact.changes.len()} />
                </div>
                <div class="flex items-center gap-2 mb-3"><Icon name="layers" color={GREEN} /><div class="font-semibold" text_size={px(13.)}>{"模块与核心符号"}</div><div class="flex-1" />{muted("选择模块，查看符号")}</div>
                <div class="grid grid-cols-2 gap-3">
                    {for (card, module) in modules.iter().map(|card| (card, &self.data.map.modules[card.module])) {
                        <div id={("module", card.module)} class="p-4 rounded-xl border bg-white cursor-pointer min-w-0" border_color={rgb(LINE)} hoverClass="bg-[#f8fafc]"
                            focusable tabIndex={0} focusClass="border-[#267b62] bg-[#eef6f2]"
                            onClick={cx.listener({ let index = card.module; move |this, _, _, cx| {
                                let path = &this.data.map.modules[index].path;
                                this.selected = this.data.symbols.symbols.iter().position(|symbol| &symbol.location.file == path).unwrap_or(0);
                                this.page = Page::Symbols; cx.notify();
                            }})}>
                            <div class="flex items-center gap-2 mb-3"><FileBadge path={module.path.clone()} /><div class="font-medium truncate flex-1" text_size={px(12.)}>{module.path.clone()}</div><Badge label={module.symbol_count.to_string()} /></div>
                            {for symbol in card.symbols.iter().map(|index| &self.data.symbols.symbols[*index]) {
                                <div class="flex items-center gap-2 mt-2"><SymbolBadge kind={symbol.kind.clone()} /><div class="truncate" text_size={px(11.)} text_color={rgb(MUTED)}>{symbol.qualified_name.rsplit("::").next().unwrap_or(&symbol.qualified_name).to_owned()}</div></div>
                            }}
                        </div>
                    }}
                </div>
            </div>
        }.into_any_element()
    }

    fn visible_symbols(&self) -> Rc<Vec<usize>> {
        if let Some(cached) = self.symbol_filter.borrow().as_ref()
            && cached.key.matches(self)
        {
            return cached.value.clone();
        }
        let terms = QueryTerms::new(&self.search_text);
        let visible = self
            .data
            .symbols
            .symbols
            .iter()
            .enumerate()
            .filter(|(_, symbol)| {
                terms.matches_fields([
                    symbol.qualified_name.as_str(),
                    symbol.kind.as_str(),
                    symbol.location.file.as_str(),
                ])
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let value = Rc::new(visible);
        *self.symbol_filter.borrow_mut() = Some(QueryCache {
            key: QueryKey::current(self),
            value: value.clone(),
        });
        value
    }

    fn move_symbol_selection(&mut self, key: &str) -> bool {
        let visible = self.visible_symbols();
        let current = visible.iter().position(|index| *index == self.selected);
        let Some(position) = next_index(current, visible.len(), key) else {
            return false;
        };
        self.selected = visible[position];
        self.symbol_scroll
            .scroll_to_item(position, ScrollStrategy::Center);
        true
    }

    fn symbols(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let visible = self.visible_symbols();
        let count = visible.len();
        let active = visible
            .iter()
            .copied()
            .find(|index| *index == self.selected)
            .or_else(|| visible.first().copied());
        let list = uniform_list("symbol-search-list", count, cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
            range.map(|row| {
                let index = visible[row]; let symbol = &this.data.symbols.symbols[index];
                rsx! {
                    <div id={("symbol", index)} class="w-full min-w-0 px-4 h-[64px] flex items-center gap-3 border-b cursor-pointer" border_color={rgb(LINE)}
                        bg={rgb(if Some(index) == active { 0xeef6f1 } else { 0xffffff })} hoverClass="bg-[#f3f6fa]"
                        focusable tabIndex={0} focusClass="bg-[#dcebe4]"
                        onClick={cx.listener(move |this, _, _, cx| { this.selected = index; cx.notify(); })}>
                        <SymbolBadge kind={symbol.kind.clone()} />
                        <div class="flex-1 min-w-0">
                            <div class="font-medium truncate" text_size={px(12.)}>{symbol.qualified_name.clone()}</div>
                            <div base={muted(format!("{}:{} · {}", symbol.location.file, symbol.location.line, symbol.kind))} class="mt-1 truncate" text_size={px(10.)} />
                        </div>
                        <Icon name="chevron-right" size={12u32} color={0xc0c8d3u32} />
                    </div>
                }
            }).collect::<Vec<_>>()
        })).track_scroll(self.symbol_scroll.clone());
        rsx! {
            <div class="flex flex-1 min-h-0 border rounded-xl overflow-hidden bg-white" border_color={rgb(LINE)}>
                <div id="symbol-results" class="flex flex-col flex-1 min-h-0 min-w-0"
                    focusable tabIndex={0}
                    onKeyDown={cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                        if !event.keystroke.modifiers.modified() && this.move_symbol_selection(&event.keystroke.key) {
                            cx.stop_propagation(); cx.notify();
                        }
                    })}>
                    <PanelHeader title="所有符号" count={SharedString::from(count.to_string())}><span text_size={px(10.)} text_color={rgb(MUTED)}>{"⌘T 搜索 · ↑↓ 选择"}</span></PanelHeader>
                    <div base={list} class="flex-1 min-h-0" />
                    {...(count == 0).then(|| rsx! { <EmptyState label="没有匹配的符号" /> })}
                </div>
                <div id="symbol-detail-scroll" class="w-[360px] flex-shrink-0 border-l bg-[#fcfcfe] overflow-y-scroll" border_color={rgb(LINE)}
                    whenSome={(active.and_then(|index| self.data.symbols.symbols.get(index)), |panel, symbol| panel.child(self.symbol_details(symbol, "head", cx)))} />
            </div>
        }.into_any_element()
    }
}

impl Render for Desktop {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.page {
            Page::Review => self.review(cx),
            Page::Overview => self.overview(cx),
            Page::Symbols => self.symbols(cx),
            Page::Dependencies => self.dependencies(cx),
            Page::Files => self.files(cx),
            Page::Search => self.search(cx),
            Page::Graph => self.graph(cx),
            Page::Metrics => self.measurements(cx),
            Page::Bookmarks => self.bookmarks(cx),
            Page::Analysis => self.analysis_panel(cx),
            Page::Explorer => self.explorer_panel(cx),
        };
        rsx! {
            <div class="size-full flex flex-col bg-[#f3f5f8]" text_color={rgb(INK)} font_family=".SystemUIFont" text_size={px(13.)}
                track_focus={&self.focus}
                onAction={cx.listener(|this, _: &Refresh, _, cx| this.refresh(None, cx))}
                onAction={cx.listener(|this, _: &OpenWorkspace, _, cx| this.open_workspace(cx))}
                onAction={|_: &Close, window, _| window.remove_window()}
                onAction={cx.listener(|this, _: &FindText, window, cx| { this.page = Page::Search; this.query.focus_handle(cx).focus(window); cx.notify(); })}
                onAction={cx.listener(|this, _: &FindFile, window, cx| { this.page = Page::Files; this.query.focus_handle(cx).focus(window); cx.notify(); })}
                onAction={cx.listener(|this, _: &FindSymbol, window, cx| { this.page = Page::Symbols; this.query.focus_handle(cx).focus(window); cx.notify(); })}
                onAction={cx.listener(|this, _: &Back, _, cx| this.travel(false, cx))}
                onAction={cx.listener(|this, _: &Forward, _, cx| this.travel(true, cx))}
                onAction={cx.listener(|this, _: &ToggleBookmark, _, cx| this.toggle_bookmark(cx))}
                onAction={cx.listener(|this, _: &FocusLine, window, cx| { this.page = Page::Files; this.line_query.focus_handle(cx).focus(window); this.line_query.update(cx, |input, cx| input.select_all_value(cx)); cx.notify(); })}
                onAction={cx.listener(|this, _: &GoToLine, window, cx| this.go_to_line(window, cx))}
                onMouseMove={cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                    if let Some((outline, start, width)) = this.pane_drag {
                        if !event.dragging() { this.pane_drag = None; return; }
                        let delta = f32::from(event.position.x) - start;
                        if outline { this.session.outline_width = Some((width - delta).clamp(140., 360.)); }
                        else { this.session.file_panel_width = Some((width + delta).clamp(160., 400.)); }
                        cx.notify();
                    }
                })}
                onMouseUp={(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| { if this.pane_drag.take().is_some() { if let Err(error) = this.session.save(&this.launch.data) { this.message = error.to_string(); } cx.notify(); } }))}>

                <div class="flex flex-1 min-h-0">
                    {self.sidebar(cx)}
                    <div class="flex flex-col flex-1 min-w-0">
                        {self.header(cx)}
                        {self.workspace_tabs(cx)}
                        <div class="p-5 flex flex-col flex-1 min-h-0">{self.page_heading()}{content}</div>
                    </div>
                </div>
                {self.statusbar()}
            </div>
        }
    }
}

fn gap_description(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "semantic_untrusted" => (
            "尚未运行语义索引",
            "本次只使用语法候选，没有运行仓库构建脚本或过程宏。词法绑定与遮蔽尚未解析。",
        ),
        "revision_semantic_unavailable" => (
            "Base 侧无匹配语义索引",
            "使用独立的 L1 语法事实分析提交侧，不能作为完整语义影响。",
        ),
        "macro_not_expanded" => (
            "宏展开不在分析范围",
            "宏生成的引用需要结合源码与测试进一步核查。",
        ),
        "closure_owner_not_modeled" => ("闭包归属尚未建模", "闭包内的调用尚未完整归属到外围符号。"),
        "callback_invocation_not_modeled" => (
            "回调调用尚未建模",
            "函数体已有独立归属；尚未推断回调调用方及动态传递。",
        ),
        _ => (
            "分析范围缺口",
            "该项已由引擎报告。具体字段与原始证据可通过导出报告查看。",
        ),
    }
}

pub fn check_native_text(system: &gpui::TextSystem) -> Result<()> {
    let ui_font = system.resolve_font(&gpui::font(".SystemUIFont"));
    let narrow = system.typographic_bounds(ui_font, px(16.), 'i')?;
    let wide = system.typographic_bounds(ui_font, px(16.), 'W')?;
    // NoopTextSystem returns the same placeholder bounds for every glyph.
    ensure!(
        wide.size.width > narrow.size.width && wide.size.height > px(0.),
        "GPUI has no native text backend; enable its macOS font-kit feature"
    );
    let cjk_font = system.resolve_font(&gpui::font("PingFang SC"));
    let cjk = system.typographic_bounds(cjk_font, px(16.), '中')?;
    ensure!(
        cjk.size.width > px(0.) && cjk.size.height > px(0.),
        "CJK glyphs are unavailable"
    );
    Ok(())
}

pub fn run() -> Result<()> {
    let launch = Launch::discover()?;
    let mut data = if launch.data.is_file() {
        Preview::load(&launch.data)?
    } else {
        let workspace = launch.workspace.clone().unwrap_or(std::env::current_dir()?);
        Preview {
            name: workspace
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            workspace,
            example: launch.example,
            ..Default::default()
        }
    };
    let opened_review = if let Some(id) = &launch.review_id {
        let workspace = launch.workspace.as_ref().unwrap_or(&data.workspace);
        let client = client::Client::new(&launch.repository, workspace);
        let (captured, review) = client.capture_review(id, &client::Cancellation::default())?;
        data = captured;
        Some(review)
    } else {
        None
    };
    let initial_workspace = if data.symbols.snapshot_id.is_empty() {
        Some(data.workspace.clone())
    } else {
        launch
            .workspace
            .clone()
            .filter(|workspace| workspace != &data.workspace)
    };
    let check_navigation = if launch.check_ui {
        data.symbols
            .symbols
            .iter()
            .find(|s| s.kind == "function")
            .map(|symbol| {
                let query = client::Query {
                    symbol: symbol.symbol_id.clone(),
                    snapshot: data.symbols.snapshot_id.clone(),
                    epoch: data.symbols.epochs["semantic"].as_u64().unwrap_or(0),
                    direction: "both".into(),
                    depth: 2,
                    references: false,
                };
                client::navigate(&launch.repository, &data.workspace, &query)
                    .map(|navigation| (symbol.symbol_id.clone(), navigation))
            })
            .transpose()?
    } else {
        None
    };
    let application = Application::new().with_assets(icons::UiAssets);
    check_native_text(&application.text_system())?;
    application.run(move |cx: &mut App| {
        cx.on_action(|_: &Quit, cx| cx.quit());
        crate::input::bind_keys(cx);
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-w", Close, None),
            KeyBinding::new("cmd-r", Refresh, None),
            KeyBinding::new("cmd-o", OpenWorkspace, None),
            KeyBinding::new("cmd-f", FindText, None),
            KeyBinding::new("cmd-p", FindFile, None),
            KeyBinding::new("cmd-t", FindSymbol, None),
            KeyBinding::new("alt-left", Back, None),
            KeyBinding::new("alt-right", Forward, None),
            KeyBinding::new("cmd-d", ToggleBookmark, None),
            KeyBinding::new("cmd-l", FocusLine, None),
            KeyBinding::new("enter", GoToLine, Some("SemweftLine")),
        ]);
        cx.set_menus(vec![Menu {
            name: "Semweft".into(),
            items: vec![
                MenuItem::action("打开工作区…", OpenWorkspace),
                MenuItem::action("刷新视图", Refresh),
                MenuItem::separator(),
                MenuItem::action("退出 Semweft", Quit),
            ],
        }]);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(1430.), px(900.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(1180.), px(760.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Semweft · 代码分析工作台".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                let check_ui = launch.check_ui;
                let entity = cx.new(|cx| {
                    let mut view = Desktop::new(launch, data, cx);
                    if let Some(review) = opened_review {
                        view.install_review(review, cx);
                    }
                    if let Some((symbol, navigation)) = check_navigation {
                        view.navigation_symbol = symbol;
                        view.navigation.result = navigation;
                    }
                    if check_ui && view.session.bookmarks.is_empty() && !view.source_file.is_empty()
                    {
                        view.session.bookmarks.push(Bookmark {
                            file: view.source_file.clone(),
                            line: 1,
                            label: "Native render check".into(),
                            side: "head".into(),
                        });
                    }
                    view.focus.focus(window);
                    if let Some(workspace) = initial_workspace {
                        view.refresh(Some(workspace), cx);
                    }
                    view
                });
                if check_ui {
                    check_start(entity.clone(), 0, window);
                }
                entity
            },
        )
        .expect("Unable to open the GPUI window");
        cx.activate(true);
    });
    Ok(())
}

mod source_view;
mod workbench;

fn check_start(view: Entity<Desktop>, retries: usize, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        if view.read(cx).busy {
            assert!(retries < 7200, "Initial capture did not finish");
            check_start(view, retries + 1, window);
            return;
        }
        assert!(
            !view.read(cx).data.symbols.snapshot_id.is_empty(),
            "{}",
            view.read(cx).message
        );
        check_views(view, 0, window);
    });
    window.refresh();
}

// Native rendering check: no screenshots, recording or accessibility automation.
fn check_views(view: Entity<Desktop>, index: usize, window: &mut Window) {
    let pages = [
        Page::Files,
        Page::Symbols,
        Page::Search,
        Page::Dependencies,
        Page::Metrics,
        Page::Bookmarks,
        Page::Graph,
        Page::Review,
        Page::Overview,
        Page::Analysis,
        Page::Explorer,
    ];
    window.on_next_frame(move |window, cx| {
        if let Some(page) = pages.get(index) {
            if index == 0 {
                use gpui::EntityInputHandler;
                view.update(cx, |this, cx| {
                    this.query.update(cx, |input, cx| {
                        input.replace_text_in_range(None, "中文😀", window, cx);
                        assert_eq!(
                            input.selected_text_range(false, window, cx).unwrap().range,
                            4..4
                        );
                        input.replace_and_mark_text_in_range(
                            Some(0..2),
                            "库存",
                            Some(0..2),
                            window,
                            cx,
                        );
                        assert_eq!(input.value(), "库存😀");
                        assert_eq!(
                            input.selected_text_range(false, window, cx).unwrap().range,
                            0..2
                        );
                        input.unmark_text(window, cx);
                        input.clear(cx);
                    })
                });
            }
            view.update(cx, |this, cx| {
                this.page = *page;
                cx.notify();
            });
            check_views(view, index + 1, window);
        } else {
            check_variants(view, 0, window);
        }
    });
    window.refresh();
}

fn check_variants(view: Entity<Desktop>, index: usize, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        view.update(cx, |this, cx| {
            match index {
                0..=2 => {
                    this.page = Page::Review;
                    this.tab = [Tab::Impacts, Tab::Changes, Tab::Gaps][index];
                }
                3 => {
                    this.page = Page::Graph;
                    this.references = true;
                }
                4 => {
                    this.navigation.busy = true;
                }
                5 => {
                    this.navigation.busy = false;
                    this.navigation.result.relations.clear();
                    this.navigation.error = "Native check: error state".into();
                }
                6..=7 => {
                    this.page = Page::Search;
                    this.search_text = if index == 6 {
                        "fn"
                    } else {
                        "__semweft_no_match_7c5e3a__"
                    }
                    .into();
                    (this.search_hits, this.search_total) =
                        this.data.text_search(&this.search_text);
                }
                8 => {
                    this.page = Page::Bookmarks;
                    this.session.bookmarks.clear();
                }
                9 => {
                    this.page = Page::Files;
                    this.source_file.clear();
                    this.source_lines.clear();
                    this.source_code = SourceDocument::default();
                    this.busy = true;
                }
                10..=11 => {
                    this.busy = false;
                    this.page = Page::Review;
                    this.tab = Tab::Changes;
                    this.side = if index == 10 { "base" } else { "head" };
                    this.selected = this
                        .data
                        .impact
                        .changes
                        .iter()
                        .position(|change| change.base_symbol.is_some())
                        .unwrap_or(0);
                }
                12..=18 => {
                    this.page = Page::Graph;
                    this.references = false;
                    if index == 12 {
                        this.navigation.result.relations = this.data.impact.relations.clone();
                        this.navigation_symbol = this
                            .navigation
                            .result
                            .relations
                            .first()
                            .map(|relation| relation.from.clone())
                            .unwrap_or_default();
                    }
                    this.check_graph_variant(index - 12);
                }
                19 => {
                    this.page = Page::Files;
                    let file = this
                        .data
                        .sources
                        .iter()
                        .find(|(file, source)| {
                            this.data
                                .base_sources
                                .get(*file)
                                .is_some_and(|base| base != *source)
                        })
                        .map(|(file, _)| file.clone())
                        .unwrap_or_else(|| this.data.sources.keys().next().cloned().unwrap());
                    this.open_location(file, 1, true, cx);
                    this.session.compare_sources = true;
                    this.prepare_diff();
                    assert!(!this.diff_view.diff.rows.is_empty());
                    this.session.file_panel_width = Some(180.);
                    this.session.outline_width = Some(160.);
                }
                _ => {
                    this.focus.focus(window);
                }
            }
            cx.notify();
        });
        if index < 20 {
            check_variants(view, index + 1, window);
        } else {
            check_shortcuts(view, 0, window);
        }
    });
    window.refresh();
}

// Dispatch through GPUI's rendered action tree, including bubbling from the input.
fn check_shortcuts(view: Entity<Desktop>, step: usize, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        match step {
            0 => window.dispatch_action(Box::new(FindText), cx),
            1 => {
                use gpui::EntityInputHandler;
                assert!(
                    view.read(cx).page == Page::Search,
                    "FindText did not reach the RSX listener"
                );
                let query = view.read(cx).query.clone();
                assert!(query.focus_handle(cx).is_focused(window));
                query.update(cx, |input, cx| {
                    input.replace_text_in_range(None, "中文😀", window, cx)
                });
                window.dispatch_action(Box::new(crate::input::SelectAll), cx);
            }
            2 => {
                use gpui::EntityInputHandler;
                view.read(cx).query.clone().update(cx, |input, cx| {
                    assert_eq!(
                        input.selected_text_range(false, window, cx).unwrap().range,
                        0..4
                    );
                });
                window.dispatch_action(Box::new(crate::input::Backspace), cx);
            }
            3 => {
                assert!(
                    view.read(cx).query.read(cx).value().is_empty(),
                    "Input action was not delivered"
                );
                window.dispatch_action(Box::new(FindSymbol), cx);
            }
            4 => {
                assert!(
                    view.read(cx).page == Page::Symbols,
                    "FindSymbol did not bubble from the input"
                );
                window.dispatch_action(Box::new(FindFile), cx);
            }
            _ => {
                assert!(
                    view.read(cx).page == Page::Files,
                    "FindFile did not reach the RSX listener"
                );
                source_view::check_source_navigation(view, 0, 0, window);
                return;
            }
        }
        check_shortcuts(view, step + 1, window);
    });
    window.refresh();
}

#[cfg(test)]
mod keyboard_tests {
    use super::{Tab, review_source_location};
    use crate::model::{Change, ImpactRow, Location, Relation, Symbol};

    fn location(file: &str) -> Location {
        Location {
            file: file.into(),
            line: 7,
            ..Default::default()
        }
    }

    fn symbol(file: &str) -> Symbol {
        Symbol {
            location: location(file),
            ..Default::default()
        }
    }

    #[test]
    fn review_enter_respects_filters_and_side_identity() {
        let rows = vec![ImpactRow {
            key: "row".into(),
            sides: vec![
                Relation {
                    side: "head".into(),
                    location: location("head-relation.rs"),
                    ..Default::default()
                },
                Relation {
                    side: "base".into(),
                    location: location("base-relation.rs"),
                    ..Default::default()
                },
            ],
        }];
        let changes = vec![
            Change {
                head_symbol: Some(symbol("head-only.rs")),
                ..Default::default()
            },
            Change {
                base_symbol: Some(symbol("base-change.rs")),
                head_symbol: Some(symbol("head-change.rs")),
                ..Default::default()
            },
        ];

        assert!(
            review_source_location(Tab::Impacts, &rows, &changes, &[1], 0, "head").is_none(),
            "a filtered-out row must not be opened"
        );
        for (side, expected) in [("head", "head-relation.rs"), ("base", "base-relation.rs")] {
            assert_eq!(
                review_source_location(Tab::Impacts, &rows, &changes, &[0], 0, side)
                    .unwrap()
                    .file,
                expected
            );
        }
        assert_eq!(
            review_source_location(Tab::Changes, &rows, &changes, &[1], 1, "base")
                .unwrap()
                .file,
            "base-change.rs"
        );
        assert_eq!(
            review_source_location(Tab::Changes, &rows, &changes, &[1], 1, "head")
                .unwrap()
                .file,
            "head-change.rs"
        );
        assert!(
            review_source_location(Tab::Changes, &rows, &changes, &[0], 0, "base").is_none(),
            "a head-only change must not reuse head coordinates on the base side"
        );
        assert!(review_source_location(Tab::Gaps, &rows, &changes, &[0], 0, "head").is_none());
    }
}
