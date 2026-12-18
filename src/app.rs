use crate::config::{self, EffectiveWorktreeConfig, ProjectSettings, UserConfig};
use crate::github::{GithubError, GithubItem};
use crate::mux::{KeyChord, MuxEvent, MuxState, Pane, PaneLaunch, PaneSpec, PrefixState};
use crate::notifications::{NotificationKind, NotificationRequest, NotificationWorker};
use crate::project_labels;
use crate::scratchpad::Scratchpad;
use crate::session::manager;
use crate::session::tmux::{self, TmuxSessionRef, TmuxSupport};
use crate::session::worktree::{
    self, CreatedWorktree, CreationProgress, ManagedWorktree, WorktreeState,
};
use crate::session::Session;
use crate::snippets::{SnippetModal, SnippetUpdate};
use crate::terminal_pane::TerminalManager;
use crate::theme::{Theme, ThemeName};
use crate::updater::{UpdateCheckResult, UpdateInfo, UpdateInstallOutcome, UpdateInstallResult};
use crate::workspace_state;
use anyhow::{Context, Result};
use fuzzy_matcher::skim::SkimMatcherV2;
use fuzzy_matcher::FuzzyMatcher;
use ratatui::layout::Rect;
use ratatui::text::Line;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use crate::config::GithubCommentFilter;

/// Whether a session's folder falls under a hidden path the user wrote.
///
/// A path written from its root, `D:\Workspace\scratch` or `/tmp`, hides that folder
/// and everything in it. A name without a root, `scratch` or `scratch\runs`, hides
/// every folder of that name wherever it is. The second was not understood at all:
/// such an entry was compared with the start of the full path, matched nothing, and
/// said nothing, so the setting looked as if it was not applied. A bare name is what
/// the session list itself shows for a project, and so what people type. Either way
/// only whole folder names match, so `/tmp` leaves `/tmp2` alone.
fn path_has_prefix(path: &str, prefix: &str) -> bool {
    let separator = std::path::MAIN_SEPARATOR;
    let (path, prefix) = if cfg!(windows) {
        (
            path.replace('/', "\\").to_lowercase(),
            prefix.replace('/', "\\").to_lowercase(),
        )
    } else {
        (path.to_string(), prefix.to_string())
    };
    // `Path::is_absolute` will not do: on Windows it is false for `\tmp`.
    let from_the_root =
        prefix.starts_with(separator) || (cfg!(windows) && prefix.as_bytes().get(1) == Some(&b':'));
    if from_the_root {
        return path == prefix
            || if prefix.ends_with(separator) {
                path.starts_with(&prefix)
            } else {
                path.strip_prefix(&prefix)
                    .is_some_and(|remainder| remainder.starts_with(separator))
            };
    }
    let names = |text: &str| -> Vec<String> {
        text.split(separator)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect()
    };
    let wanted = names(&prefix);
    !wanted.is_empty()
        && names(&path)
            .windows(wanted.len())
            .any(|run| run == wanted.as_slice())
}

/// Which surface the user is looking at: the session list, or a live session pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    List,
    Attached(crate::mux::PaneId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceFocus {
    Chat,
    Scratchpad,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceHelp {
    Scratchpad,
}

/// A `/` search in the help popup, for finding a key by what it does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HelpSearch {
    pub query: String,
    /// Still typing. Once confirmed the arrows scroll again and n/N step instead.
    pub typing: bool,
    /// The help line the search has landed on.
    pub focus: Option<usize>,
    /// Bring `focus` into view on the next draw, the only place that knows the
    /// height. Doing it on every draw would stop the user scrolling away from it.
    pub reveal: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceAreas {
    /// The focused session's chat box.
    pub chat: Rect,
    /// Every session on screen. Also the record of what the user can see, which is
    /// what decides whether a session's output repaints and whether it notifies.
    pub chats: Vec<crate::ui::ChatSlot>,
    /// Where each split put its members, for dragging and resizing.
    pub splits: Vec<crate::ui::SplitGeometry>,
    pub tabs: Rect,
    pub scratchpad: Option<Rect>,
    pub terminal: Option<Rect>,
    pub split_collapsed: bool,
    /// The screen the areas were laid out for, so they can be laid out again between
    /// frames.
    pub screen: Rect,
}

/// A border on the attached screen that can be dragged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Divider {
    /// The boundary in front of member `index` of the split at `path` in the tab's
    /// layout, shared with the member before it.
    Split { path: Vec<usize>, index: usize },
    /// The scratchpad column's left edge.
    ScratchpadDock,
    /// The terminal strip's top edge.
    TerminalDock,
}

impl WorkspaceAreas {
    pub fn from_layout(layout: &crate::ui::AttachedLayout) -> Self {
        Self {
            chat: layout.chat,
            chats: layout.chats.clone(),
            splits: layout.splits.clone(),
            tabs: layout.tabs,
            scratchpad: layout.scratchpad,
            terminal: layout.terminal,
            split_collapsed: layout.split_collapsed,
            screen: layout.screen,
        }
    }

    /// The border under the pointer that can be dragged to resize what is either side.
    pub fn divider_at(&self, column: u16, row: u16) -> Option<Divider> {
        let along = |area: Rect| column >= area.x && column < area.right();
        let down = |area: Rect| row >= area.y && row < area.bottom();
        // Each boundary is the later member's leading edge. Inner splits are listed
        // first, so a click where a nested boundary meets an outer one picks the
        // nested one — the shorter line, which is the one aimed at.
        for split in &self.splits {
            let (across_start, across_length) = split.across;
            let within = |at: u16| at >= across_start && at < across_start + across_length;
            for (index, start) in split.starts.iter().enumerate().skip(1) {
                let hit = match split.direction {
                    crate::mux::SplitDirection::Columns => column == *start && within(row),
                    crate::mux::SplitDirection::Rows => row == *start && within(column),
                };
                if hit {
                    return Some(Divider::Split {
                        path: split.path.clone(),
                        index,
                    });
                }
            }
        }
        if let Some(area) = self.scratchpad {
            if column == area.x && down(area) {
                return Some(Divider::ScratchpadDock);
            }
        }
        if let Some(area) = self.terminal {
            if row == area.y && along(area) {
                return Some(Divider::TerminalDock);
            }
        }
        None
    }

    /// The session whose chat box is under the pointer, border included.
    pub fn chat_at(&self, column: u16, row: u16) -> Option<crate::mux::PaneId> {
        self.chats
            .iter()
            .find(|slot| {
                column >= slot.area.x
                    && column < slot.area.right()
                    && row >= slot.area.y
                    && row < slot.area.bottom()
            })
            .map(|slot| slot.pane)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Search,
    Rename,
    ConfirmDelete,
    ConfirmForceDelete,
    ConfirmTakeover,
    /// Asks how the inactive favorites should be opened.
    FavoriteOpen,
    /// Asks whether a new session should run in the project as-is or in a worktree.
    NewSessionKind,
    FilterProject,
    /// Adding a folder as a project, so it can be chosen before it has any sessions.
    NewProject,
    Help,
    Settings,
    ProjectSettings,
    BranchName,
    /// Choosing a closed workspace to bring back.
    RecoverWorkspace,
    /// Pane switcher opened with `prefix w`.
    PaneList,
    Scratchpad,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortField {
    LastUsed,
    Created,
    Name,
    Project,
}

#[derive(Debug, Clone)]
pub enum NewSessionRequest {
    // Chosen before CST hands over the terminal, so the session can be made a favorite
    // while there is still a CST to write the config.
    Normal {
        cwd: String,
        session_id: String,
    },
    Tmux {
        cwd: String,
        title: String,
    },
    TmuxResume {
        session_id: String,
        cwd: String,
        title: String,
    },
    Worktree {
        source_project: String,
        branch: String,
        config: EffectiveWorktreeConfig,
        session_id: String,
    },
    TmuxWorktree {
        source_project: String,
        branch: String,
        config: EffectiveWorktreeConfig,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorktreeLaunchTarget {
    #[default]
    Standard,
    Tmux,
}

/// A worktree being created on its own thread, and the tab its session will open in.
#[derive(Debug, Clone)]
pub struct PreparingWorktree {
    pub pane: crate::mux::PaneId,
    pub branch: String,
    pub progress: Arc<CreationProgress>,
    /// Make the session a favorite once it starts; a worktree that never gets one
    /// leaves nothing behind in the favorites.
    pub favorite: bool,
}

/// What the thread behind a [`PreparingWorktree`] sends back.
#[derive(Debug)]
pub struct WorktreeOutcome {
    pub created: Result<CreatedWorktree>,
    /// For a tmux target, the tmux session started in the new worktree. Started on the
    /// same thread because the tmux server start and its startup grace block too.
    pub tmux: Option<Result<TmuxSessionRef>>,
}

/// Where a session started from the split picker goes once it exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSplit {
    pub direction: crate::mux::SplitDirection,
    /// The session it is split beside.
    pub anchor: crate::mux::PaneId,
    /// Chosen in the project picker; until then, the flow is still choosing.
    pub project: Option<String>,
}

/// A tmux launch deferred to the main loop: starting a tmux server and waiting out the
/// startup grace takes long enough that the key handler must not block on it before
/// anything is painted.
#[derive(Debug, Clone)]
pub enum PendingTmuxLaunch {
    New {
        cwd: String,
        title: String,
    },
    Resume {
        session_id: String,
        cwd: String,
        title: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateRestartRequest {
    pub panes: Vec<UpdateRestartPane>,
    pub focused_session_id: Option<String>,
    /// Tabs holding more than one session, so they come back that way.
    pub windows: Vec<crate::mux::split::SavedWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateRestartPane {
    pub pane_id: Option<crate::mux::PaneId>,
    pub copilot_running: bool,
    pub terminal_generation: Option<u64>,
    pub session_id: String,
    pub cwd: PathBuf,
    pub title: String,
}

#[derive(Debug, Clone)]
pub enum DeleteTarget {
    SessionOnly,
    Managed {
        entry: Box<ManagedWorktree>,
        state: WorktreeState,
    },
}

#[derive(Debug, Clone)]
pub struct TakeoverTarget {
    pub id: String,
    pub cwd: String,
    pub title: String,
    pub dir_path: PathBuf,
    pub pids: Vec<u32>,
    pub resume_in_tmux: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsEditField {
    Model,
    MaxAutopilotContinues,
    ThreadTrustedAuthors,
    ThreadWakeupsPerHour,
    HiddenTitlePrefixes,
    HiddenPathPrefixes,
    HiddenProjects,
    BranchPrefix,
    WorktreeRoot,
    MuxPrefix,
    TerminalShell,
    NtfyServer,
    NtfyTopic,
    NtfyAccessToken,
    TelegramBotToken,
}

/// The Theme row's key among the settings rows.
pub const THEME_SETTINGS_ROW: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    General,
    Filters,
    Worktrees,
    Terminal,
    Notifications,
    Telegram,
    Threads,
}

impl SettingsSection {
    pub const ALL: [Self; 7] = [
        Self::General,
        Self::Worktrees,
        Self::Terminal,
        Self::Notifications,
        Self::Telegram,
        Self::Threads,
        Self::Filters,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Filters => "Filters",
            Self::Worktrees => "Worktrees",
            Self::Terminal => "Terminal",
            Self::Notifications => "Notifications",
            Self::Telegram => "Telegram",
            Self::Threads => "Threads",
        }
    }

    pub const fn rows(self) -> &'static [usize] {
        match self {
            Self::General => &[0, 1, 2, 18, 3],
            Self::Filters => &[16, 17, 30, 19],
            Self::Worktrees => &[4, 5],
            Self::Terminal => &[6, 7, 8],
            Self::Notifications => &[9, 10, 11, 12, 13, 14, 15],
            // Numbered after everything else rather than renumbering: the indices are
            // keys, not positions.
            Self::Threads => &[20, 21, 22, 23],
            Self::Telegram => &[24, 25, 26, 27, 28, 29],
        }
    }

    pub fn next(self, forward: bool) -> Self {
        let index = Self::ALL
            .iter()
            .position(|section| *section == self)
            .unwrap_or(0);
        let next = if forward {
            (index + 1) % Self::ALL.len()
        } else {
            (index + Self::ALL.len() - 1) % Self::ALL.len()
        };
        Self::ALL[next]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePicker {
    pub original: ThemeName,
    pub selected: usize,
}

impl ThemePicker {
    pub fn selected_theme(self) -> ThemeName {
        ThemeName::ALL[self.selected.min(ThemeName::ALL.len() - 1)]
    }

    /// Move the selection `amount` rows through `order`, the themes as the picker
    /// lists them, stopping at either end. `selected` stays what it always was, a
    /// theme's place in [`ThemeName::ALL`]: which theme, not which row, so starring a
    /// theme moves its row without moving the selection off it.
    pub fn move_by(&mut self, amount: isize, order: &[ThemeName]) {
        let selected = self.selected_theme();
        let row = order
            .iter()
            .position(|theme| *theme == selected)
            .unwrap_or_default();
        let last = order.len().saturating_sub(1) as isize;
        let row = (row as isize).saturating_add(amount).clamp(0, last) as usize;
        if let Some(theme) = order.get(row) {
            self.selected = ThemeName::ALL
                .iter()
                .position(|candidate| candidate == theme)
                .unwrap_or_default();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubTab {
    Overview,
    Comments,
    Files,
}

impl GithubTab {
    pub fn index(self) -> usize {
        match self {
            Self::Overview => 0,
            Self::Comments => 1,
            Self::Files => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesPane {
    Tree,
    Diff,
}

/// One of the inspector's scrollbars, named so a drag stays attached to the bar it
/// grabbed instead of re-deciding on every pointer move — which would hand the
/// gesture to a neighbour the moment the pointer strayed off the track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubScrollbar {
    /// The Overview and Comments text.
    Body,
    /// The changed-file tree on the Files tab.
    Tree,
    /// The diff beside it.
    Diff,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubInspectorScreen {
    NumberPrompt,
    Loading,
    Choose {
        issue_or_pull_request: Box<GithubItem>,
        discussion: Box<GithubItem>,
    },
    Ready(GithubItem),
    Error(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CopilotReviewStatus {
    #[default]
    Idle,
    Requesting,
    Requested,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubInspector {
    pub screen: GithubInspectorScreen,
    pub copilot_review_status: CopilotReviewStatus,
    pub comment_filter: GithubCommentFilter,
    pub input: String,
    pub prompt_error: Option<String>,
    pub tab: GithubTab,
    pub scroll_offsets: [usize; 3],
    pub max_scroll: usize,
    pub selected_file: usize,
    /// Which half of the Files tab receives keys.
    pub files_pane: FilesPane,
    /// Selected row of the flattened changed-file tree.
    pub tree_selected: usize,
    pub tree_offset: usize,
    pub visible_tree_rows: usize,
    /// Directories the user collapsed; everything else stays expanded.
    pub collapsed_dirs: std::collections::BTreeSet<String>,
    /// Pane rectangles from the last draw, so the mouse can target them.
    pub tree_area: Rect,
    pub diff_area: Rect,
    /// Area the Overview and Comments text scrolls in, so its scrollbar can be found.
    pub body_area: Rect,
    /// Scrollbar the pointer grabbed, held until the button is released so the
    /// gesture survives the pointer wandering off the track.
    pub scrollbar_drag: Option<GithubScrollbar>,
    pub diff_scroll: usize,
    pub diff_horizontal: usize,
    pub max_diff_scroll: usize,
    pub max_diff_horizontal: usize,
    pub diff_render_cache: Option<DiffRenderCache>,
    pub request_id: u64,
    pub request_cwd: Option<PathBuf>,
    pub number: Option<u64>,
    pub lookup_kind: crate::github::GithubLookupKind,
}

impl GithubInspector {
    #[cfg(any(test, feature = "screenshots"))]
    pub fn number_prompt() -> Self {
        Self::number_prompt_with_filter(GithubCommentFilter::All)
    }

    pub fn number_prompt_with_filter(comment_filter: GithubCommentFilter) -> Self {
        Self {
            screen: GithubInspectorScreen::NumberPrompt,
            copilot_review_status: CopilotReviewStatus::Idle,
            comment_filter,
            input: String::new(),
            prompt_error: None,
            tab: GithubTab::Overview,
            scroll_offsets: [0; 3],
            max_scroll: 0,
            selected_file: 0,
            files_pane: FilesPane::Tree,
            tree_selected: 0,
            tree_offset: 0,
            visible_tree_rows: 0,
            collapsed_dirs: std::collections::BTreeSet::new(),
            tree_area: Rect::default(),
            diff_area: Rect::default(),
            body_area: Rect::default(),
            scrollbar_drag: None,
            diff_scroll: 0,
            diff_horizontal: 0,
            max_diff_scroll: 0,
            max_diff_horizontal: 0,
            diff_render_cache: None,
            request_id: 0,
            request_cwd: None,
            number: None,
            lookup_kind: crate::github::GithubLookupKind::Auto,
        }
    }

    pub fn ready_item(&self) -> Option<&GithubItem> {
        match &self.screen {
            GithubInspectorScreen::Ready(item) => Some(item),
            _ => None,
        }
    }

    pub fn can_request_copilot_review(&self) -> bool {
        matches!(
            self.ready_item(),
            Some(GithubItem::PullRequest(pull))
                if !pull.merged && pull.common.state.eq_ignore_ascii_case("open")
        )
    }

    pub fn can_filter_comments(&self) -> bool {
        self.tab == GithubTab::Comments
            && matches!(self.ready_item(), Some(GithubItem::PullRequest(_)))
    }

    pub fn cycle_comment_filter(&mut self) {
        if !self.can_filter_comments() {
            return;
        }
        self.comment_filter = self.comment_filter.next();
        self.scroll_offsets[GithubTab::Comments.index()] = 0;
        self.max_scroll = 0;
        self.scrollbar_drag = None;
    }

    pub fn choose_item(&mut self, kind: crate::github::GithubLookupKind) -> Option<GithubItem> {
        let GithubInspectorScreen::Choose {
            issue_or_pull_request,
            discussion,
        } = &self.screen
        else {
            return None;
        };
        let item = match kind {
            crate::github::GithubLookupKind::IssueOrPullRequest => {
                issue_or_pull_request.as_ref().clone()
            }
            crate::github::GithubLookupKind::Discussion => discussion.as_ref().clone(),
            crate::github::GithubLookupKind::Auto => return None,
        };
        self.lookup_kind = kind;
        self.screen = GithubInspectorScreen::Ready(item.clone());
        self.reset_navigation();
        Some(item)
    }

    pub fn tab_count(&self) -> usize {
        self.ready_item()
            .map(|item| if item.is_pull_request() { 3 } else { 2 })
            .unwrap_or(0)
    }

    pub fn cycle_tab(&mut self, forward: bool) {
        let count = self.tab_count();
        if count == 0 {
            return;
        }
        let current = self.tab.index().min(count - 1);
        let next = if forward {
            (current + 1) % count
        } else if current == 0 {
            count - 1
        } else {
            current - 1
        };
        self.tab = match next {
            0 => GithubTab::Overview,
            1 => GithubTab::Comments,
            _ => GithubTab::Files,
        };
        self.max_scroll = 0;
        self.files_pane = FilesPane::Tree;
    }

    pub fn active_scroll(&self) -> usize {
        self.scroll_offsets[self.tab.index()]
    }

    pub fn set_active_scroll(&mut self, offset: usize) {
        self.scroll_offsets[self.tab.index()] = offset.min(self.max_scroll);
    }

    pub fn scroll_active_by(&mut self, amount: isize) {
        let current = self.active_scroll();
        let next = if amount < 0 {
            current.saturating_sub(amount.unsigned_abs())
        } else {
            current.saturating_add(amount as usize)
        };
        self.set_active_scroll(next);
    }

    /// Put the tree cursor on the first file so the diff pane has something to
    /// show as soon as a pull request opens.
    pub fn select_first_tree_file(&mut self) {
        let Some(item) = self.ready_item() else {
            return;
        };
        let rows = crate::ui::file_tree::build_rows(item.files(), &self.collapsed_dirs);
        if let Some(row) = rows.iter().position(|row| row.file_index().is_some()) {
            self.tree_selected = row;
            self.selected_file = rows[row].file_index().unwrap_or(0);
        }
    }

    fn reset_navigation(&mut self) {
        self.tab = GithubTab::Overview;
        self.scroll_offsets = [0; 3];
        self.max_scroll = 0;
        self.selected_file = 0;
        self.files_pane = FilesPane::Tree;
        self.tree_selected = 0;
        self.tree_offset = 0;
        self.visible_tree_rows = 0;
        self.collapsed_dirs.clear();
        self.tree_area = Rect::default();
        self.diff_area = Rect::default();
        self.body_area = Rect::default();
        self.scrollbar_drag = None;
        self.diff_scroll = 0;
        self.diff_horizontal = 0;
        self.max_diff_scroll = 0;
        self.max_diff_horizontal = 0;
        self.diff_render_cache = None;
    }
}

pub struct GithubLoadResult {
    request_id: u64,
    result: std::result::Result<crate::github::FetchedItem, GithubError>,
    lookup_kind: crate::github::GithubLookupKind,
    /// A background refresh of something already on screen.
    ///
    /// These must never replace the view with a spinner or an error: the user
    /// is reading a perfectly good copy.
    revalidation: bool,
    reference_generation: Option<u64>,
}

pub struct GithubPatchResult {
    request_id: u64,
    result: std::result::Result<Vec<(String, Option<String>)>, GithubError>,
}

struct GithubReviewResult {
    request_id: u64,
    result: std::result::Result<(), GithubError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRenderCache {
    pub file_index: usize,
    pub line_count: usize,
    pub max_width: usize,
    pub lines: Vec<Line<'static>>,
}

/// An item kept around so reopening it is instant.
struct CachedGithubItem {
    repository: crate::github::RepositoryRef,
    number: u64,
    lookup_kind: crate::github::GithubLookupKind,
    item: GithubItem,
}

/// How many recently viewed items stay in memory.
///
/// Items are small next to the cost of refetching them, and the working set is
/// however many pull requests one conversation refers to.
const GITHUB_CACHE_LIMIT: usize = 12;

/// How often the focused pane is scanned for `#1234` references.
const REFERENCE_SCAN_INTERVAL: Duration = Duration::from_millis(750);
const REFERENCE_REVALIDATE_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Slowest the scan backs off to after repeated lookup failures.
const REFERENCE_SCAN_BACKOFF_LIMIT: Duration = Duration::from_secs(60);

/// What each `#1234` seen in a repository turned out to be.
type ReferenceLookup = std::collections::HashMap<
    (crate::github::RepositoryRef, u64),
    Option<crate::github::ReferenceStatus>,
>;

/// One batch of answers coming back from a lookup.
struct ResolvedReferences {
    repository: crate::github::RepositoryRef,
    statuses: Vec<(u64, Option<crate::github::ReferenceStatus>)>,
    periodic: bool,
    periodic_batch_len: usize,
    generations: HashMap<u64, u64>,
}

/// How often the session list rescans Copilot's history while it is on screen.
///
/// Every scan reads each session's folder, thousands of them on a long-used machine:
/// about a second of disk work here for 2,000. Returning to the list rescans as well,
/// and `F5` is there for when even that is too long to wait.
const SESSION_REFRESH_INTERVAL: Duration = Duration::from_secs(120);
/// Coming back to the list rescans too, but not if a scan finished this recently, or
/// flicking between a session and the list would chain one scan after another.
const SESSION_REFRESH_MIN_GAP: Duration = Duration::from_secs(10);

/// What the session catalog scan in flight is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionLoad {
    /// The first scan after starting; the list may be holding only favorites.
    Startup,
    /// A rescan of a complete list. `requested` is whether the user asked for it, and
    /// so whether it is shown at all: a timed one changes rows silently or not at all.
    Refresh { requested: bool },
}

struct PendingExternalSession {
    next_attempt: Instant,
    deadline: Instant,
    /// What was selected when the launch started; focus only moves to the new
    /// session if the user has not selected something else in the meantime.
    selection_at_launch: Option<String>,
}

pub struct App {
    pub sessions: Vec<Session>,
    pub filtered_indices: Vec<usize>,
    pub selected: usize,
    pub scroll_offset: usize,
    /// Session id currently being dragged through the favorite order, if any.
    ///
    /// Held by id rather than row index so re-sorting after each move cannot lose
    /// track of what the user grabbed.
    pub grabbed_favorite: Option<String>,
    pub mode: Mode,
    pub search_query: String,
    pub show_hidden_sessions: bool,
    /// How many sessions the hidden rules alone keep out of the list as it is
    /// filtered now, or mark as normally hidden while they are being shown. The
    /// header says it, so that a list with things missing gives its reason.
    pub hidden_count: usize,
    pub rename_input: String,
    pub project_filter: Option<String>,
    /// Project root of the directory `cst` was launched from (git-aware).
    /// `None` when the launch directory is not inside a Git repository.
    pub cwd_project: Option<String>,
    /// Raw directory `cst` was launched from.
    pub cwd: Option<String>,
    pub unique_projects: Vec<String>,
    /// What each root in `unique_projects` is shown as: its last component, or more of
    /// its path when another root ends the same way. Rebuilt whenever that list is.
    project_labels: HashMap<String, String>,
    pub project_selected: usize,
    pub project_scroll_offset: usize,
    pub project_visible_rows: usize,
    pub project_search_query: String,
    pub sort_field: SortField,
    pub detail_loaded_for: Option<String>,
    /// Selection waiting out a settle delay before its (large) event log is read.
    pub detail_pending: Option<(String, std::time::Instant)>,
    pub should_quit: bool,
    /// First visible line of the help popup, which is taller than it can draw.
    pub help_scroll: usize,
    pub help_search: Option<HelpSearch>,
    pub should_resume: Option<(String, String)>, // (session_id, cwd)
    pub should_attach_tmux: Option<TmuxSessionRef>,
    pub should_new_session: Option<NewSessionRequest>,
    pub status_message: Option<String>,
    pub visible_rows: usize,
    pub update_info: Option<UpdateInfo>,
    pub update_receiver: Option<mpsc::Receiver<UpdateCheckResult>>,
    pub update_install_receiver: Option<mpsc::Receiver<UpdateInstallResult>>,
    session_load_receiver: Option<mpsc::Receiver<crate::session::loader::SessionLoadResult>>,
    session_load_kind: SessionLoad,
    /// When the last catalog scan finished; the timed rescan counts from here.
    last_session_scan: Instant,
    /// Set on returning to the list, which is when sessions started elsewhere are
    /// most likely to be looked for.
    session_refresh_on_return: bool,
    /// Sessions CST changed itself while a rescan was in flight. The worker may have
    /// read them before the change, so for these its copy is the stale one.
    sessions_changed_during_scan: HashSet<String>,
    pub update_check_requested: bool,
    pub installed_update_version: Option<String>,
    pub update_notice: Option<String>,
    pub confirm_update_restart: bool,
    /// Release notes to show once after an update, or on demand from the palette.
    pub whats_new: Option<crate::ui::whats_new::WhatsNewScreen>,

    /// Where thread subscriptions and held messages live.
    ///
    /// A field rather than a call to `state_root()` at each use, so a test can point it
    /// at a temporary directory. Without that, anything exercising delivery writes into
    /// the running user's real state — which is how this field came to exist.
    pub thread_state_root: PathBuf,

    /// The open thread inbox, if the user has asked to see what is waiting.
    ///
    /// Holds only a cursor: the items themselves live in `thread_pending`, so acting on
    /// one cannot leave the modal showing a stale copy of what it just changed.
    pub thread_inbox: Option<usize>,

    /// Notices waiting on the user, cached so drawing a frame is not a file read.
    ///
    /// Refreshed whenever the watcher records something and whenever the user acts on a
    /// notice. The file behind it is the truth; this is a copy for the renderer.
    pub thread_pending: Vec<crate::threads::Notice>,

    /// How many notices are still CST's to deal with rather than the user's.
    ///
    /// Only here so the idle tick can decide it has nothing to do without reading the
    /// state file five times a minute forever. Our own watcher announces what it writes,
    /// but every other CST running on this machine writes the same file and tells us
    /// nothing, so the cache is only trusted while `thread_state_seen` still matches.
    thread_live_notices: usize,

    /// When the state file had last been written as of the cache above being filled.
    thread_state_seen: Option<std::time::SystemTime>,

    /// The last reason the thread watcher gave for not working.
    ///
    /// Kept so it can be said once. The watcher already backs off; a status line
    /// repeating the same failure every minute would only train the user to ignore it.
    pub thread_watch_notice: Option<String>,

    /// Where the Telegram channel keeps its state. A field for the same reason as
    /// `thread_state_root`: tests point it at a temporary directory.
    pub telegram_state_root: PathBuf,
    /// When `telegram.json` had last been written as of this process last reading it.
    telegram_state_seen: Option<std::time::SystemTime>,
    /// Replies on disk as of that reading, so the idle tick can skip the file.
    telegram_live_replies: usize,
    /// Follows and peeks on disk as of that reading; the panes they want are here or
    /// elsewhere, and only reading the file says which.
    telegram_live_views: usize,
    /// Follows whose closing edit this process has already handed to the sender, so
    /// the pass after does not close them a second time before the record goes.
    telegram_closing: std::collections::HashSet<String>,
    /// Keys still to play into a question form, one per pump pass so the form has
    /// time to redraw between them and the UI never waits on a sleep.
    telegram_keys: std::collections::VecDeque<(crate::mux::PaneId, crate::telegram::answer::Key)>,
    telegram_key_due: Option<std::time::Instant>,
    /// Sends to Telegram from this process. Polling lives with the mux services.
    telegram_worker: Option<crate::telegram::worker::TelegramWorker>,
    telegram_pending: usize,
    /// The last reason the Telegram channel gave for not working, said once.
    pub telegram_notice: Option<String>,
    /// The setup wizard, while it is open over Global Settings.
    pub telegram_wizard: Option<crate::telegram::wizard::Wizard>,
    /// Where the wizard drew its deep link this frame, to make it a real hyperlink.
    pub telegram_wizard_link: Option<crate::ui::hyperlinks::HyperlinkRun>,
    #[cfg(test)]
    pub telegram_outbound: Vec<crate::telegram::worker::Outbound>,
    pub restart_after_update: Option<UpdateRestartRequest>,
    update_restart_requested: bool,
    notification_worker: Option<NotificationWorker>,
    notification_pending: usize,
    notification_drain_started: Option<Instant>,
    notification_cycle_offsets: HashMap<String, u64>,
    config_reload_pending: bool,
    global_config_path: PathBuf,
    applied_config_revision: Option<config::ConfigRevision>,
    config_watch_revision: Arc<std::sync::Mutex<Option<config::ConfigRevision>>>,
    settings_config_revision: Option<config::ConfigRevision>,
    last_config_reload_attempt: Instant,
    #[cfg(test)]
    pub notification_requests: Vec<NotificationRequest>,
    /// Links a click asked to open, recorded instead of launching a browser or Explorer.
    #[cfg(test)]
    pub opened_links: Vec<crate::links::Target>,

    /// CST is running on a remote host the user reached over SSH.
    ///
    /// Anything CST launches then starts on that host, not on the machine the user is
    /// looking at, so it must not try to open files on their behalf.
    pub over_ssh: bool,
    /// How the outer terminal can be shown a picture, decided once at startup.
    pub host_graphics: crate::image_viewer::HostGraphics,
    /// The picture open over the attached view, if any.
    pub image_viewer: Option<crate::image_viewer::ImageViewer>,
    /// A closed viewer's Sixel is still on the terminal, so the next frame has to wipe
    /// the screen first. ratatui only rewrites cells that changed, and a blank cell of
    /// the popup over a blank cell of the pane is no change where the theme gives both
    /// the same colour, which left strips of the picture on every empty row.
    pub picture_left_on_screen: bool,
    /// The list of what is running behind a session, when open.
    pub background_popup: Option<crate::background::Popup>,
    /// The box a message to every open session is being typed in, when open.
    pub broadcast: Option<crate::broadcast::Composer>,
    /// Broadcasts waiting for a session to be able to take them.
    pub broadcast_queue: Vec<crate::broadcast::Queued>,
    /// When marked processes were last checked for having exited.
    background_checked: Instant,
    /// The background summary last drawn for the focused session, to repaint when
    /// its age moves on.
    background_summary_shown: Option<String>,
    #[cfg(test)]
    pub update_install_requested_for: Option<String>,
    pub config: UserConfig,
    pub copilot_home: PathBuf,
    pub settings_selected: usize,
    pub settings_section: SettingsSection,
    pub settings_editing: Option<SettingsEditField>,
    pub settings_input: String,
    pub theme_picker: Option<ThemePicker>,
    pub theme_picker_hits: Vec<(Rect, usize)>,
    theme_picker_last_click: Option<(usize, Instant)>,
    /// The picker was opened by itself, from Command Search, not from its row in
    /// Settings: leaving it leaves Settings too.
    theme_picker_alone: bool,
    theme_save_reloaded_external: bool,
    pub project_settings: Option<ProjectSettings>,
    pub project_settings_selected: usize,
    pub project_settings_editing: bool,
    pub project_settings_input: String,
    pub new_project: crate::new_project::NewProjectDialog,
    pub branch_input: String,
    pub branch_config: Option<EffectiveWorktreeConfig>,
    pub worktree_launch_target: WorktreeLaunchTarget,
    pub pending_delete: Option<DeleteTarget>,
    pub pending_takeover: Option<TakeoverTarget>,
    /// Present only when multiplexing is enabled; owns every live pane.
    pub mux: Option<MuxState>,
    tmux_sessions: HashMap<String, TmuxSessionRef>,
    /// Decided once at startup; every surface that offers a tmux action consults this
    /// instead of probing the system, so tests can state either answer anywhere.
    pub tmux_support: TmuxSupport,
    next_tmux_refresh: Instant,
    last_tmux_refresh_error: Option<String>,
    pub confirm_end_tmux: Option<TmuxSessionRef>,
    pub view: View,
    /// Rows/cols available to a pane, kept in sync with the terminal size.
    pub pane_size: (u16, u16),
    pub pane_origin: (u16, u16),
    /// Set when the user tries to quit while panes are still running.
    pub confirm_quit: bool,
    /// Highlighted row in the pane switcher.
    pub pane_selected: usize,
    /// What has been typed into the pane switcher to narrow its rows.
    pub pane_filter: String,
    /// The pane switcher is choosing a session to split with, in this direction,
    /// rather than one to switch to.
    pub split_picker: Option<crate::mux::SplitDirection>,
    /// A session being started from the split picker, to open beside `anchor`
    /// rather than in a tab of its own. Cleared whenever that flow is left.
    pub new_split: Option<NewSplit>,
    /// The session being started should be a favorite from the start. Lives as long as
    /// `new_split` does: the new-session question and, for a worktree, the branch name
    /// that follows it.
    pub new_session_favorite: bool,
    /// When this instance started; with the pid, what its workspace record is named by.
    pub instance_started_at: chrono::DateTime<chrono::Utc>,
    /// Where workspace records are kept, or `None` to keep none (tests).
    pub workspace_record_root: Option<PathBuf>,
    /// The last record written, to write again only when the workspace changes.
    last_workspace_record: Option<crate::recovery::WorkspaceRecord>,
    last_workspace_record_at: Option<std::time::Instant>,
    /// Workspaces of closed CSTs that could be brought back, newest first.
    pub recoverable: Vec<crate::recovery::Recoverable>,
    pub recover_selected: usize,
    /// A click that only moved focus to another split owns the rest of its gesture,
    /// so the session it landed in never sees a release without a press.
    pub swallow_mouse_until_up: bool,
    /// Dock sizes the user has dragged to. Kept for as long as CST runs.
    pub dock_sizes: crate::ui::DockSizes,
    /// The border being dragged, which owns the gesture until the button comes up.
    pub dragging_divider: Option<Divider>,
    /// The `mux` value stored on disk, so a `--mux` / `--no-mux` override for this
    /// invocation is never accidentally persisted by the settings popup.
    pub mux_on_disk: bool,
    /// Directory of the last focused pane, captured before panes are torn down so the
    /// shell wrapper can still auto-`cd` there.
    pub exit_dir: Option<String>,
    /// Worktrees being created behind tabs already open for their sessions.
    pub preparing_worktrees: Vec<PreparingWorktree>,
    pub pending_tmux_launch: Option<PendingTmuxLaunch>,
    pub scratchpad: Option<Scratchpad>,
    pub scratchpad_owner: Option<crate::mux::PaneId>,
    pub scratchpad_open: HashSet<crate::mux::PaneId>,
    pub terminal: TerminalManager,
    pub terminal_owner: Option<crate::mux::PaneId>,
    pub terminal_open: HashSet<crate::mux::PaneId>,
    pub workspace_focus: WorkspaceFocus,
    pub terminal_focused: bool,
    pub workspace_help: Option<WorkspaceHelp>,
    pub snippet_modal: Option<SnippetModal>,
    pub command_palette: Option<crate::command_palette::CommandPalette>,
    pub workspace_areas: WorkspaceAreas,
    /// The pane a tab drag is carrying, from the press on its tab until release.
    pub dragging_tab: Option<crate::mux::PaneId>,
    pub tab_menu: Option<crate::ui::tab_menu::TabMenu>,
    pub host_sequences: Vec<Vec<u8>>,
    pub github_inspector: Option<GithubInspector>,
    github_request_receiver: Option<mpsc::Receiver<GithubLoadResult>>,
    github_request_cancel: Option<Arc<AtomicBool>>,
    github_patch_receiver: Option<mpsc::Receiver<GithubPatchResult>>,
    github_patch_cancel: Option<Arc<AtomicBool>>,
    github_review_receiver: Option<mpsc::Receiver<GithubReviewResult>>,
    github_review_cancel: Option<Arc<AtomicBool>>,
    github_repo_receiver: Option<mpsc::Receiver<(PathBuf, Option<crate::github::RepositoryRef>)>>,
    github_reference_receiver: Option<mpsc::Receiver<ResolvedReferences>>,
    /// What each seen `#1234` points at; `None` means "not a reference".
    ///
    /// Negative answers are kept deliberately: a terminal is full of numbers
    /// that merely look like references, and re-asking about them every second
    /// would be worse than useless.
    github_references: ReferenceLookup,
    github_reference_generations: HashMap<(crate::github::RepositoryRef, u64), u64>,
    next_github_reference_generation: u64,
    github_reference_repo: Option<crate::github::RepositoryRef>,
    github_reference_scan: Option<Instant>,
    /// Grows when lookups fail, so a broken network is not hammered.
    github_reference_interval: Duration,
    github_reference_refreshed_at: HashMap<(crate::github::RepositoryRef, u64), Instant>,
    github_reference_periodic_remaining: HashMap<crate::github::RepositoryRef, Vec<u64>>,
    /// Repositories already resolved, keyed by working directory.
    github_repositories: std::collections::HashMap<PathBuf, Option<crate::github::RepositoryRef>>,
    /// Most recently viewed items, newest last.
    github_cache: Vec<CachedGithubItem>,
    next_github_request_id: u64,
    pending_external_sessions: HashMap<String, PendingExternalSession>,
    workspace_state_enabled: bool,
    /// Disabled in tests so reordering favorites never rewrites the real user config.
    config_persistence_enabled: bool,
    workspace_state_root: PathBuf,
}

impl App {
    pub fn new(sessions: Vec<Session>, config: UserConfig) -> Self {
        let unique_projects = extract_unique_projects(&sessions, &config.projects);
        let project_labels = project_labels::label_map(&unique_projects);
        let filtered_indices: Vec<usize> = (0..sessions.len()).collect();
        let mux_on_disk = config.mux;
        let mux = config.mux.then(|| new_mux(&config));

        let mut app = App {
            sessions,
            filtered_indices,
            selected: 0,
            scroll_offset: 0,
            grabbed_favorite: None,
            mode: Mode::Normal,
            search_query: String::new(),
            show_hidden_sessions: false,
            hidden_count: 0,
            rename_input: String::new(),
            project_filter: None,
            cwd_project: None,
            cwd: None,
            unique_projects,
            project_labels,
            project_selected: 0,
            project_scroll_offset: 0,
            project_visible_rows: 10,
            project_search_query: String::new(),
            sort_field: SortField::LastUsed,
            detail_loaded_for: None,
            detail_pending: None,
            should_quit: false,
            help_scroll: 0,
            help_search: None,
            should_resume: None,
            should_attach_tmux: None,
            should_new_session: None,
            status_message: None,
            visible_rows: 20,
            update_info: None,
            update_receiver: None,
            update_install_receiver: None,
            session_load_receiver: None,
            session_load_kind: SessionLoad::Startup,
            last_session_scan: Instant::now(),
            session_refresh_on_return: false,
            sessions_changed_during_scan: HashSet::new(),
            update_check_requested: false,
            installed_update_version: None,
            update_notice: None,
            confirm_update_restart: false,
            whats_new: None,
            thread_state_root: crate::threads::store::state_root(),
            thread_inbox: None,
            thread_pending: Vec::new(),
            thread_live_notices: 0,
            thread_state_seen: None,
            thread_watch_notice: None,
            telegram_state_root: crate::telegram::store::state_root(),
            telegram_state_seen: None,
            telegram_live_replies: 0,
            telegram_live_views: 0,
            telegram_closing: std::collections::HashSet::new(),
            telegram_keys: std::collections::VecDeque::new(),
            telegram_key_due: None,
            telegram_worker: None,
            telegram_pending: 0,
            telegram_notice: None,
            telegram_wizard: None,
            telegram_wizard_link: None,
            #[cfg(test)]
            telegram_outbound: Vec::new(),
            restart_after_update: None,
            update_restart_requested: false,
            notification_worker: None,
            notification_pending: 0,
            notification_drain_started: None,
            notification_cycle_offsets: HashMap::new(),
            config_reload_pending: false,
            global_config_path: config::config_path(),
            applied_config_revision: None,
            config_watch_revision: Arc::new(std::sync::Mutex::new(None)),
            settings_config_revision: None,
            last_config_reload_attempt: Instant::now() - Duration::from_secs(1),
            #[cfg(test)]
            notification_requests: Vec::new(),
            #[cfg(test)]
            opened_links: Vec::new(),
            over_ssh: crate::links::running_over_ssh(|name| std::env::var_os(name).is_some()),
            // Tests draw half-blocks whatever terminal they run in, so a frame means the
            // same thing on every machine.
            host_graphics: if cfg!(test) {
                crate::image_viewer::HostGraphics::HalfBlocks
            } else {
                crate::image_viewer::detect_host_graphics(|name| std::env::var_os(name).is_some())
            },
            image_viewer: None,
            picture_left_on_screen: false,
            background_popup: None,
            broadcast: None,
            broadcast_queue: Vec::new(),
            background_checked: Instant::now(),
            background_summary_shown: None,
            #[cfg(test)]
            update_install_requested_for: None,
            config,
            copilot_home: crate::session::loader::copilot_home(),
            settings_selected: 0,
            settings_section: SettingsSection::General,
            settings_editing: None,
            settings_input: String::new(),
            theme_picker: None,
            theme_picker_hits: Vec::new(),
            theme_picker_last_click: None,
            theme_picker_alone: false,
            theme_save_reloaded_external: false,
            project_settings: None,
            project_settings_selected: 0,
            project_settings_editing: false,
            project_settings_input: String::new(),
            new_project: Default::default(),
            branch_input: String::new(),
            branch_config: None,
            worktree_launch_target: WorktreeLaunchTarget::Standard,
            pending_delete: None,
            pending_takeover: None,
            mux,
            tmux_sessions: HashMap::new(),
            tmux_support: TmuxSupport::detect(),
            next_tmux_refresh: Instant::now(),
            last_tmux_refresh_error: None,
            confirm_end_tmux: None,
            view: View::List,
            pane_size: (24, 80),
            pane_origin: (0, 0),
            confirm_quit: false,
            pane_selected: 0,
            pane_filter: String::new(),
            split_picker: None,
            new_split: None,
            new_session_favorite: false,
            instance_started_at: chrono::Utc::now(),
            // Never the real state directory from a test.
            workspace_record_root: (!cfg!(test)).then(crate::recovery::root),
            last_workspace_record: None,
            last_workspace_record_at: None,
            recoverable: Vec::new(),
            recover_selected: 0,
            swallow_mouse_until_up: false,
            dock_sizes: crate::ui::DockSizes::default(),
            dragging_divider: None,
            mux_on_disk,
            exit_dir: None,
            preparing_worktrees: Vec::new(),
            pending_tmux_launch: None,
            scratchpad: None,
            scratchpad_owner: None,
            scratchpad_open: HashSet::new(),
            terminal: TerminalManager::default(),
            terminal_owner: None,
            terminal_open: HashSet::new(),
            workspace_focus: WorkspaceFocus::Chat,
            // DECSET 1004 reports future focus transitions, not initial state. Treat a
            // newly launched tab as unattended until FocusGained or real input proves
            // otherwise; favorite tabs often finish startup after becoming background.
            terminal_focused: false,
            workspace_help: None,
            snippet_modal: None,
            command_palette: None,
            workspace_areas: WorkspaceAreas::default(),
            dragging_tab: None,
            tab_menu: None,
            host_sequences: Vec::new(),
            github_inspector: None,
            github_request_receiver: None,
            github_request_cancel: None,
            github_patch_receiver: None,
            github_patch_cancel: None,
            github_review_receiver: None,
            github_review_cancel: None,
            github_repositories: std::collections::HashMap::new(),
            github_repo_receiver: None,
            github_reference_receiver: None,
            github_references: ReferenceLookup::new(),
            github_reference_generations: HashMap::new(),
            next_github_reference_generation: 1,
            github_reference_repo: None,
            github_reference_scan: None,
            github_reference_interval: REFERENCE_SCAN_INTERVAL,
            github_reference_refreshed_at: HashMap::new(),
            github_reference_periodic_remaining: HashMap::new(),
            github_cache: Vec::new(),
            next_github_request_id: 1,
            pending_external_sessions: HashMap::new(),
            workspace_state_enabled: true,
            config_persistence_enabled: true,
            workspace_state_root: workspace_state::workspace_root(),
        };
        app.apply_filter();
        app
    }

    /// Config as it should be written to disk, with any per-invocation override undone.
    pub fn persistable_config(&self) -> UserConfig {
        let mut config = self.config.clone();
        config.mux = self.mux_on_disk;
        config
    }

    /// Change the saved multiplexer setting, and the mode of this run along with it.
    ///
    /// The run follows even when it was started with `--mux` or `--no-mux`: an update
    /// restart always passes one of the two, so a toggle that deferred to the flag would
    /// stop working after the first update. The main loop does the actual switch.
    pub fn set_mux_setting(&mut self, enabled: bool) {
        self.mux_on_disk = enabled;
        self.config.mux = enabled;
        self.status_message = Some(
            if enabled {
                "Multiplexer on: sessions open as tabs inside CST"
            } else if self.mux_can_stop() {
                "Multiplexer off: sessions open in the terminal"
            } else {
                "Multiplexer off: sessions open in the terminal once the open tabs are closed"
            }
            .to_string(),
        );
    }

    /// Whether the multiplexer can be taken down without ending a session with it.
    pub fn mux_can_stop(&self) -> bool {
        self.mux.as_ref().is_none_or(|mux| mux.panes.is_empty())
            && self.preparing_worktrees.is_empty()
            && self.pending_tmux_launch.is_none()
    }

    pub fn start_mux(&mut self) {
        if self.mux.is_none() {
            self.mux = Some(new_mux(&self.config));
        }
    }

    pub fn stop_mux(&mut self) {
        debug_assert!(
            self.mux_can_stop(),
            "stopping the multiplexer would end sessions"
        );
        self.mux = None;
        // The launcher has no attached screen to draw, whatever led here.
        self.view = View::List;
        // Keyed by pane id, and a multiplexer started later numbers its panes from 1
        // again: a leftover entry would open a panel on a session that never had one.
        self.scratchpad_open.clear();
        self.terminal_open.clear();
    }

    /// Open the pane switcher, pre-selecting the currently focused pane.
    pub fn open_pane_list(&mut self) {
        let Some(mux) = self.mux.as_ref() else {
            return;
        };
        if mux.panes.is_empty() {
            self.status_message = Some("No running sessions".to_string());
            return;
        }
        // New Copilot sessions do not exist on disk until the child has started. Refresh
        // only the live pane ids here: walking the user's entire Copilot history would
        // make opening this tiny switcher noticeably slow.
        self.refresh_live_pane_sessions();
        self.pane_filter.clear();
        let mux = self.mux.as_ref().expect("multiplexer checked above");
        self.pane_selected = mux
            .focused
            .and_then(|id| mux.panes.iter().position(|pane| pane.id == id))
            .unwrap_or(0);
        self.workspace_focus = WorkspaceFocus::Chat;
        self.terminal.unfocus();
        self.split_picker = None;
        self.view = View::List;
        self.mode = Mode::PaneList;
    }

    /// Open the pane switcher to choose a session to put beside the focused one.
    ///
    /// Unlike the plain switcher this stays on the attached screen. Leaving it would
    /// resize every session to the list's full width and back again, making each one
    /// on screen reflow twice just to open a menu.
    pub fn open_split_picker(&mut self, direction: crate::mux::SplitDirection) {
        if self.mux.is_none() || !matches!(self.view, View::Attached(_)) {
            return;
        }
        let candidates = self.split_candidates();
        // Nothing to bring in, so the other direction means "turn the split". Without
        // this, a tab holding every session could never go from side by side to
        // stacked. Starting a new session that way is still one key away: the same
        // direction again opens the picker.
        if candidates.is_empty()
            && self
                .mux
                .as_mut()
                .is_some_and(|mux| mux.turn_split(direction))
        {
            self.status_message = Some(format!("Sessions now {}", direction.label()));
            self.refresh_workspace_areas();
            return;
        }
        self.refresh_live_pane_sessions();
        self.split_picker = Some(direction);
        self.pane_filter.clear();
        self.reset_pane_selection();
        self.mode = Mode::PaneList;
    }

    /// Narrow the pane switcher to what has been typed so far.
    pub fn set_pane_filter(&mut self, filter: String) {
        self.pane_filter = filter;
        self.reset_pane_selection();
    }

    /// Put the pane switcher's highlight on its first session. In the split picker
    /// row 0 starts a new session, so it is only chosen when nothing else matches.
    fn reset_pane_selection(&mut self) {
        self.pane_selected =
            usize::from(self.split_picker.is_some() && !self.pane_list_ids().is_empty());
    }

    /// The rows the pane switcher shows: every session, or when picking a split only
    /// those not already on screen, narrowed to what has been typed.
    ///
    /// Matches stay in tab order rather than by score: every row is labelled with its
    /// tab number, and a list that reshuffles on each keystroke is harder to read
    /// than one that only loses rows.
    pub fn pane_list_ids(&self) -> Vec<crate::mux::PaneId> {
        let ids = if self.split_picker.is_some() {
            self.split_candidates()
        } else {
            self.mux
                .as_ref()
                .map(|mux| mux.panes.iter().map(|pane| pane.id).collect())
                .unwrap_or_default()
        };
        let query = self.pane_filter.trim();
        let Some(mux) = self.mux.as_ref().filter(|_| !query.is_empty()) else {
            return ids;
        };
        let matcher = SkimMatcherV2::default();
        ids.into_iter()
            .filter(|id| {
                let Some(pane) = mux.pane(*id) else {
                    return false;
                };
                // Everything the row shows, so whatever can be read there can be typed.
                let project = pane
                    .cwd
                    .file_name()
                    .map(|name| name.to_string_lossy())
                    .unwrap_or_default();
                let haystack = format!(
                    "{} {} {project}",
                    mux.tab_number(*id).unwrap_or_default(),
                    self.pane_session_title(&pane.session_id, &pane.title),
                );
                matcher.fuzzy_match(&haystack, query).is_some()
            })
            .collect()
    }

    fn split_candidates(&self) -> Vec<crate::mux::PaneId> {
        let Some(mux) = self.mux.as_ref() else {
            return Vec::new();
        };
        // Every session in another tab; picking one brings it into this one.
        mux.panes
            .iter()
            .map(|pane| pane.id)
            .filter(|id| {
                mux.focused != Some(*id)
                    && !mux
                        .current_window()
                        .is_some_and(|window| window.layout.contains(*id))
            })
            .collect()
    }

    pub fn mux_enabled(&self) -> bool {
        self.mux.is_some()
    }

    pub fn pane_is_tmux_backed(&self, pane: &Pane) -> bool {
        self.tmux_sessions.contains_key(&pane.session_id)
    }

    pub fn tmux_session_for(&self, session_id: &str) -> Option<&TmuxSessionRef> {
        self.tmux_sessions.get(session_id)
    }

    pub fn session_is_tmux_backed(&self, session_id: &str) -> bool {
        self.tmux_sessions.contains_key(session_id)
    }

    pub fn forget_tmux_session(&mut self, session_id: &str) {
        self.tmux_sessions.remove(session_id);
        if self
            .confirm_end_tmux
            .as_ref()
            .is_some_and(|reference| reference.session_id == session_id)
        {
            self.confirm_end_tmux = None;
        }
    }

    pub fn replace_tmux_session(&mut self, reference: TmuxSessionRef) {
        self.tmux_sessions
            .insert(reference.session_id.clone(), reference);
    }

    pub fn refresh_tmux_sessions(&mut self) -> bool {
        if !self.tmux_support.is_available() {
            return false;
        }
        let now = Instant::now();
        if now < self.next_tmux_refresh {
            return false;
        }
        self.next_tmux_refresh = now + Duration::from_secs(2);
        match tmux::list_live() {
            Ok(references) => {
                self.last_tmux_refresh_error = None;
                let next: HashMap<_, _> = references
                    .into_iter()
                    .map(|reference| (reference.session_id.clone(), reference))
                    .collect();
                if next == self.tmux_sessions {
                    false
                } else {
                    self.tmux_sessions = next;
                    true
                }
            }
            Err(error) => {
                // A persistent failure (held lock, broken tmux) would otherwise
                // repaint this same message every two seconds forever, burying every
                // other notice. Mention each distinct failure once and slow down;
                // the next success resets both.
                self.next_tmux_refresh = now + Duration::from_secs(30);
                let message = error.to_string();
                if self.last_tmux_refresh_error.as_deref() != Some(message.as_str()) {
                    self.status_message = Some(format!("Cannot refresh tmux sessions: {message}"));
                    self.last_tmux_refresh_error = Some(message);
                }
                false
            }
        }
    }

    pub fn open_snippets(&mut self) {
        let (global, global_error) = if self.config_persistence_enabled {
            match config::load_checked_from(&self.global_config_path) {
                Ok(persisted) => {
                    let snippets = persisted.snippets.clone();
                    self.adopt_persisted_config(persisted);
                    (snippets, None)
                }
                Err(error) => (
                    self.config.snippets.clone(),
                    Some(format!("Cannot refresh global snippets: {error}")),
                ),
            }
        } else {
            (self.config.snippets.clone(), None)
        };
        let project_root = self
            .mux
            .as_ref()
            .and_then(|mux| mux.focused_pane())
            .and_then(|pane| {
                crate::session::loader::detect_project_root(&pane.cwd.to_string_lossy())
            })
            .map(PathBuf::from);
        let (project, project_error, project_root) = match project_root {
            Some(root) => match ProjectSettings::load(&root, &self.config) {
                Ok(settings) => (settings.snippets().to_vec(), None, Some(root)),
                Err(error) => (
                    Vec::new(),
                    Some(format!("Cannot load project snippets: {error}")),
                    None,
                ),
            },
            None => (Vec::new(), None, None),
        };
        let mut modal = SnippetModal::new(global, project, project_root);
        modal.error = global_error.or(project_error);
        self.snippet_modal = Some(modal);
    }

    pub fn persist_snippets(&mut self, update: &SnippetUpdate) -> Result<()> {
        if update.project_root.is_none() && !update.project.is_empty() {
            anyhow::bail!("Project-scoped snippets require a Git project");
        }
        let mut project_settings = if update.project_dirty {
            update
                .project_root
                .as_deref()
                .map(|root| ProjectSettings::load(root, &self.config))
                .transpose()?
        } else {
            None
        };
        let previous_project = project_settings
            .as_ref()
            .map(|settings| settings.snippets().to_vec())
            .unwrap_or_default();

        if !self.config_persistence_enabled {
            self.config.snippets = update.global.clone();
            return Ok(());
        }

        if update.project_dirty && previous_project != update.original_project {
            anyhow::bail!("Project snippets changed on disk; close and reopen the snippet manager");
        }
        if update.project_dirty {
            let settings = project_settings
                .as_mut()
                .context("Project settings disappeared while saving snippets")?;
            settings.set_snippets(update.project.clone());
            settings.save()?;
        }

        if update.global_dirty {
            match config::save_global_snippets_if_unchanged(&update.original_global, &update.global)
            {
                Ok(persisted) => self.adopt_persisted_config(persisted),
                Err(error) => {
                    if update.project_dirty {
                        let settings = project_settings
                            .as_mut()
                            .context("Project settings disappeared while rolling back snippets")?;
                        settings.set_snippets(previous_project);
                        if let Err(rollback) = settings.save() {
                            return Err(error).context(format!(
                                "Failed to save global snippets; project rollback also failed: {rollback}"
                            ));
                        }
                    }
                    return Err(error).context("Failed to save global snippets");
                }
            }
        } else {
            self.config.snippets = update.global.clone();
        }
        Ok(())
    }

    fn adopt_persisted_config(&mut self, mut persisted: UserConfig) {
        // Only this instance's own settings toggle switches its live mode. Another
        // instance flipping the setting would otherwise rearrange this one under the
        // user, so the disk value is only remembered for future saves.
        let selected_id = self.selected_session().map(|session| session.id.clone());
        let favorites_changed = self.config.favorites != persisted.favorites;
        let projects_changed = self.config.projects != persisted.projects;
        let hidden_title_prefixes_changed =
            self.config.hidden_title_prefixes != persisted.hidden_title_prefixes;
        let hidden_path_prefixes_changed =
            self.config.hidden_path_prefixes != persisted.hidden_path_prefixes;
        let hidden_projects_changed = self.config.hidden_projects != persisted.hidden_projects;
        let theme_changed = self.config.theme != persisted.theme;
        let runtime_mux = self.config.mux;
        self.mux_on_disk = persisted.mux;
        persisted.mux = runtime_mux;
        match KeyChord::parse(&persisted.mux_prefix) {
            Some(prefix) => {
                if let Some(mux) = self.mux.as_mut() {
                    mux.prefix = prefix;
                }
            }
            None => {
                self.status_message = Some(format!(
                    "Cannot apply invalid mux prefix '{}' from global settings",
                    persisted.mux_prefix
                ));
                persisted.mux_prefix = self.config.mux_prefix.clone();
            }
        }
        self.config = persisted;
        if theme_changed {
            self.refresh_theme_dependents();
        }
        if let Some(settings) = self.project_settings.as_mut() {
            settings.refresh_global(&self.config);
        }
        if projects_changed || hidden_projects_changed {
            self.rebuild_unique_projects();
        }
        if favorites_changed
            || hidden_title_prefixes_changed
            || hidden_path_prefixes_changed
            || hidden_projects_changed
        {
            self.apply_filter();
            if let Some(session_id) = selected_id {
                self.focus_session(&session_id);
            }
        }
    }

    pub fn request_config_reload(&mut self) -> bool {
        if !self.config_persistence_enabled {
            return false;
        }
        if self.mode == Mode::Settings {
            if config::config_revision(&self.global_config_path)
                .ok()
                .as_ref()
                == self.settings_config_revision.as_ref()
            {
                return false;
            }
            self.config_reload_pending = true;
            return false;
        }
        self.config_reload_pending = false;
        self.last_config_reload_attempt = Instant::now();
        match config::load_existing_base_config_with_revision(&self.global_config_path) {
            Ok(Some((mut persisted, revision))) => {
                // Global snippets have an authoritative locked sidecar. Reloading the
                // base config must not replace that live snapshot with a legacy field.
                persisted.snippets = self.config.snippets.clone();
                self.adopt_persisted_config(persisted);
                self.set_applied_config_revision(revision);
                true
            }
            Ok(None) => {
                if self.applied_config_revision.is_none() {
                    self.set_applied_config_revision(config::ConfigRevision::Missing);
                } else {
                    self.config_reload_pending = true;
                }
                false
            }
            Err(error) => {
                self.config_reload_pending = true;
                self.status_message = Some(format!("Cannot reload global settings: {error}"));
                true
            }
        }
    }

    pub fn poll_config_reload(&mut self) -> bool {
        if !self.config_reload_pending
            || self.mode == Mode::Settings
            || self.last_config_reload_attempt.elapsed() < Duration::from_secs(1)
        {
            return false;
        }
        self.request_config_reload()
    }

    fn set_applied_config_revision(&mut self, revision: config::ConfigRevision) {
        self.applied_config_revision = Some(revision);
        if let Ok(mut watched) = self.config_watch_revision.lock() {
            *watched = Some(revision);
        }
    }

    pub(crate) fn config_revision_handle(
        &self,
    ) -> Arc<std::sync::Mutex<Option<config::ConfigRevision>>> {
        Arc::clone(&self.config_watch_revision)
    }

    pub(crate) fn config_revision_is_applied(&self, revision: config::ConfigRevision) -> bool {
        self.applied_config_revision == Some(revision)
    }

    pub fn begin_global_settings(&mut self) {
        self.request_config_reload();
        self.settings_selected = 0;
        self.settings_section = SettingsSection::General;
        self.settings_editing = None;
        self.settings_input.clear();
        self.theme_picker = None;
        self.theme_picker_alone = false;
        self.telegram_wizard = None;
        self.note_settings_as_read();
        self.mode = Mode::Settings;
    }

    /// Remember which saved settings the ones in memory were read from, so a save
    /// can tell whether another CST has written since and refuse to overwrite it.
    /// Call after [`Self::request_config_reload`], before changing anything.
    fn note_settings_as_read(&mut self) {
        let current = config::config_revision(&self.global_config_path).ok();
        self.settings_config_revision = (current == self.applied_config_revision)
            .then_some(current)
            .flatten();
        self.config_reload_pending = false;
    }

    /// The starred themes this CST knows, in the order the picker lists them.
    pub fn favorite_themes(&self) -> Vec<ThemeName> {
        ThemeName::ALL
            .into_iter()
            .filter(|theme| self.config.favorite_themes.contains(&theme.id()))
            .collect()
    }

    /// Every theme in the order the picker lists them: the starred ones first, then
    /// the rest, each run in [`ThemeName::ALL`]'s order.
    pub fn theme_picker_order(&self) -> Vec<ThemeName> {
        let favorites = self.favorite_themes();
        let rest = ThemeName::ALL
            .into_iter()
            .filter(|theme| !favorites.contains(theme));
        favorites.iter().copied().chain(rest).collect()
    }

    /// Star or unstar the theme the picker is on, and save that at once.
    ///
    /// At once, not with Enter: Esc in the picker means "keep my old theme", and
    /// taking a star back with it would be a surprise. The theme being previewed is
    /// not saved by this; the saved theme is still the one the picker opened on.
    pub fn toggle_theme_picker_favorite(&mut self) -> anyhow::Result<()> {
        let Some(picker) = self.theme_picker else {
            return Ok(());
        };
        let id = picker.selected_theme().id();
        let before = self.config.favorite_themes.clone();
        if before.contains(&id) {
            self.config.favorite_themes.retain(|name| *name != id);
        } else {
            self.config.favorite_themes.push(id);
        }
        self.theme_save_reloaded_external = false;
        let saved = self.save_global_settings();
        if saved.is_err() && !self.theme_save_reloaded_external {
            self.config.favorite_themes = before;
        }
        // "No favorite themes yet" may be what opened the picker, and is now untrue.
        self.status_message = None;
        saved
    }

    /// Switch to the starred theme after the current one, and save it.
    ///
    /// With a dark and a light theme starred this is the switch between them, which
    /// is what it is for: carrying a laptop outdoors and back. Saved, so every CST
    /// that is running follows.
    pub fn next_favorite_theme(&mut self) {
        let favorites = self.favorite_themes();
        if favorites.is_empty() {
            self.choose_theme();
            self.status_message =
                Some("No favorite themes yet. Press f on a theme to star it".to_string());
            return;
        }
        self.request_config_reload();
        self.note_settings_as_read();
        let favorites = self.favorite_themes();
        let current = self.config.theme;
        let next = match favorites.iter().position(|theme| *theme == current) {
            Some(at) => favorites[(at + 1) % favorites.len()],
            None => match favorites.first() {
                Some(first) => *first,
                None => return,
            },
        };
        if next == current {
            self.status_message = Some(format!(
                "{} is the only favorite theme. Star another with f in Choose theme",
                current.label()
            ));
            return;
        }
        let saved = self.save_theme(next);
        self.refresh_theme_dependents();
        self.status_message = Some(match saved {
            Ok(()) => {
                let place = favorites
                    .iter()
                    .position(|theme| *theme == next)
                    .unwrap_or_default();
                format!(
                    "Theme: {} (favorite {} of {})",
                    next.label(),
                    place + 1,
                    favorites.len()
                )
            }
            Err(error) => format!("Failed to save theme: {error}"),
        });
    }

    /// Make `selected` the saved theme. If the save is refused the old theme is put
    /// back, unless the refusal was because another CST had written the settings, in
    /// which case what it wrote has already been taken up and is left alone.
    fn save_theme(&mut self, selected: ThemeName) -> anyhow::Result<()> {
        let previous = self.config.theme;
        self.config.theme = selected;
        self.theme_save_reloaded_external = false;
        let saved = self.save_global_settings();
        if saved.is_err() && !self.theme_save_reloaded_external {
            self.config.theme = previous;
        }
        saved
    }

    pub fn theme_name(&self) -> ThemeName {
        self.theme_picker
            .map(ThemePicker::selected_theme)
            .unwrap_or(self.config.theme)
    }

    pub fn theme(&self) -> Theme {
        self.theme_name().theme()
    }

    pub fn open_theme_picker(&mut self) {
        let original = self.config.theme;
        let selected = ThemeName::ALL
            .iter()
            .position(|theme| *theme == original)
            .unwrap_or_default();
        self.theme_picker = Some(ThemePicker { original, selected });
        self.theme_picker_hits.clear();
        self.theme_picker_last_click = None;
        self.theme_save_reloaded_external = false;
        self.refresh_theme_dependents();
    }

    /// Open the theme picker by itself, over whatever is on screen.
    ///
    /// The picker lives inside Settings, which is what loads the saved settings and
    /// guards the save against another CST's, so Settings is opened under it. What
    /// differs is the way out: [`Self::leave_theme_picker_opened_alone`] closes both,
    /// so choosing a theme does not end on a settings screen nobody asked for.
    pub fn choose_theme(&mut self) {
        self.begin_global_settings();
        self.settings_section = SettingsSection::General;
        self.settings_selected = THEME_SETTINGS_ROW;
        self.open_theme_picker();
        self.theme_picker_alone = true;
    }

    pub fn theme_picker_is_alone(&self) -> bool {
        self.theme_picker_alone && self.theme_picker.is_some()
    }

    /// After a key or click the picker took: if it was opened by itself and has now
    /// closed, close the Settings under it as well. A save that failed leaves the
    /// picker open, and so leaves this alone. Nothing else in Settings was touched,
    /// so there is nothing to validate or save on the way out.
    pub fn leave_theme_picker_opened_alone(&mut self) {
        if self.theme_picker_alone && self.theme_picker.is_none() {
            self.theme_picker_alone = false;
            self.mode = Mode::Normal;
        }
    }

    pub fn move_theme_picker(&mut self, amount: isize) {
        let order = self.theme_picker_order();
        if let Some(picker) = self.theme_picker.as_mut() {
            picker.move_by(amount, &order);
            self.refresh_theme_dependents();
        }
    }

    pub fn cancel_theme_picker(&mut self) {
        if self.theme_picker.take().is_some() {
            self.theme_picker_hits.clear();
            self.theme_picker_last_click = None;
            self.refresh_theme_dependents();
        }
    }

    pub fn confirm_theme_picker(&mut self) -> anyhow::Result<()> {
        let Some(picker) = self.theme_picker else {
            return Ok(());
        };
        match self.save_theme(picker.selected_theme()) {
            Ok(()) => {
                self.theme_picker = None;
                self.theme_picker_hits.clear();
                self.theme_picker_last_click = None;
                self.refresh_theme_dependents();
                Ok(())
            }
            Err(error) => {
                if self.theme_save_reloaded_external {
                    if let Some(picker) = self.theme_picker.as_mut() {
                        picker.original = self.config.theme;
                    }
                }
                self.refresh_theme_dependents();
                Err(error)
            }
        }
    }

    fn refresh_theme_dependents(&mut self) {
        if let Some(inspector) = self.github_inspector.as_mut() {
            inspector.diff_render_cache = None;
        }
        let terminal_light_mode = self.theme_name().terminal_light_mode();
        if let Some(mux) = self.mux.as_mut() {
            for pane in &mut mux.panes {
                pane.set_terminal_light_mode(terminal_light_mode);
            }
        }
    }

    pub fn set_theme_picker_hits(&mut self, hits: Vec<(Rect, usize)>) {
        self.theme_picker_hits = hits;
    }

    pub fn select_theme_picker_at(&mut self, column: u16, row: u16) -> bool {
        let selected = self
            .theme_picker_hits
            .iter()
            .find(|(area, _)| {
                column >= area.x && column < area.right() && row >= area.y && row < area.bottom()
            })
            .map(|(_, selected)| *selected);
        if let (Some(picker), Some(selected)) = (self.theme_picker.as_mut(), selected) {
            picker.selected = selected.min(ThemeName::ALL.len() - 1);
            self.refresh_theme_dependents();
            let now = Instant::now();
            let confirm = self
                .theme_picker_last_click
                .is_some_and(|(previous, clicked)| {
                    previous == selected && clicked.elapsed() <= Duration::from_millis(500)
                });
            self.theme_picker_last_click = Some((selected, now));
            return confirm;
        }
        false
    }

    /// Status message that also warns when the prefix key had to be defaulted.
    pub fn prefix_label(&self) -> Option<String> {
        self.mux.as_ref().map(|mux| mux.prefix.label())
    }

    /// True while the prefix has been pressed and a command key is awaited.
    pub fn prefix_pending(&self) -> bool {
        self.mux
            .as_ref()
            .is_some_and(|mux| mux.prefix_state != PrefixState::Idle)
    }

    /// Open the help at the top with no search left over from last time.
    pub fn open_help(&mut self) {
        self.help_scroll = 0;
        self.help_search = None;
        self.mode = Mode::Help;
    }

    pub fn help_pending(&self) -> bool {
        self.mux
            .as_ref()
            .is_some_and(|mux| mux.prefix_state == PrefixState::Help)
    }

    pub fn layout_prefix_pending(&self) -> bool {
        self.mux
            .as_ref()
            .is_some_and(|mux| mux.prefix_state == PrefixState::Layout)
    }

    pub fn github_prefix_pending(&self) -> bool {
        self.mux
            .as_ref()
            .is_some_and(|mux| mux.prefix_state == PrefixState::Github)
    }

    /// Live panes owned by this instance, for the session list footer.
    pub fn running_pane_count(&self) -> usize {
        self.mux
            .as_ref()
            .map(|mux| mux.panes.iter().filter(|pane| pane.is_running()).count())
            .unwrap_or(0)
    }

    pub fn focused_pane_title(&self) -> Option<String> {
        self.mux
            .as_ref()
            .and_then(|mux| mux.focused_pane())
            .map(Pane::display_title)
    }

    pub fn any_pane_needs_attention(&self) -> bool {
        self.mux
            .as_ref()
            .is_some_and(|mux| mux.panes.iter().any(Pane::needs_attention))
    }

    pub fn acknowledge_focused_pane(&mut self) {
        if let Some(pane) = self.mux.as_mut().and_then(|mux| mux.focused_pane_mut()) {
            pane.acknowledge_attention();
        }
    }

    pub fn open_command_palette(&mut self) {
        self.release_favorite_grab();
        self.command_palette = Some(crate::command_palette::CommandPalette::default());
        if let Some(mux) = self.mux.as_mut() {
            mux.prefix_state = PrefixState::Idle;
        }
    }

    pub fn close_command_palette(&mut self) {
        self.command_palette = None;
    }

    pub fn open_github_inspector(&mut self) {
        if !matches!(self.view, View::Attached(_)) {
            self.status_message =
                Some("Attach to a session before inspecting a GitHub item".to_string());
            return;
        }
        self.cancel_github_request();
        self.cancel_copilot_review();
        self.github_inspector = Some(GithubInspector::number_prompt_with_filter(
            self.config.github_comment_filter,
        ));
        // Resolving the repository is a network round trip that does not depend
        // on the number, so it can happen while the user is still typing it.
        self.prefetch_github_repository();
    }

    fn prefetch_github_repository(&mut self) {
        let Some(cwd) = self
            .mux
            .as_ref()
            .and_then(|mux| mux.focused_pane())
            .map(|pane| pane.cwd.clone())
        else {
            return;
        };
        self.prefetch_github_repository_for(cwd);
    }

    /// The repository a session's folder belongs to, once `gh` has said.
    ///
    /// `None` also while the answer is on its way: the look-up is started here, so a
    /// session whose pane was never focused still gets its links from its second
    /// notification on. Never waits — this runs on the UI thread.
    fn repository_for_session(&mut self, session_id: &str) -> Option<crate::github::RepositoryRef> {
        let cwd = self
            .pane_for_session(session_id)
            .and_then(|id| self.mux.as_ref()?.pane(id))
            .map(|pane| pane.cwd.clone())?;
        match self.github_repositories.get(&cwd) {
            Some(known) => known.clone(),
            None => {
                self.prefetch_github_repository_for(cwd);
                None
            }
        }
    }

    fn prefetch_github_repository_for(&mut self, cwd: PathBuf) {
        if self.github_repositories.contains_key(&cwd) || self.github_repo_receiver.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        std::thread::spawn(move || {
            // A failure is recorded too: without it, a session outside any
            // GitHub repository would keep spawning `gh` forever.
            let resolved = crate::github::resolve_repository_for(&cwd, cancelled).ok();
            let _ = sender.send((cwd, resolved));
        });
        self.github_repo_receiver = Some(receiver);
    }

    fn poll_github_repository(&mut self) {
        let Some(receiver) = self.github_repo_receiver.as_ref() else {
            return;
        };
        match receiver.try_recv() {
            Ok((cwd, repository)) => {
                self.github_repo_receiver = None;
                self.github_repositories.insert(cwd, repository);
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => self.github_repo_receiver = None,
        }
    }

    /// Status of a `#1234` seen in the focused pane, once it is known.
    pub fn github_reference_status(&self, number: u64) -> Option<crate::github::ReferenceStatus> {
        let repository = self.github_reference_repo.as_ref()?;
        self.github_references
            .get(&(repository.clone(), number))
            .copied()
            .flatten()
    }

    /// Look up any references on screen that have not been looked up yet.
    ///
    /// One query covers every new number, so a busy screen still costs a single
    /// round trip.
    pub fn refresh_github_references(&mut self) {
        let Some(cwd) = self
            .mux
            .as_ref()
            .and_then(|mux| mux.focused_pane())
            .map(|pane| pane.cwd.clone())
        else {
            self.github_reference_repo = None;
            return;
        };
        let Some(repository) = self.github_repositories.get(&cwd).cloned().flatten() else {
            self.github_reference_repo = None;
            // Resolving the repository is what makes decoration possible at all,
            // and it is needed for the inspector anyway.
            self.prefetch_github_repository();
            return;
        };
        self.github_reference_repo = Some(repository.clone());
        if self.github_reference_receiver.is_some() {
            return;
        }
        // Scanning the whole screen every frame would be wasteful for something
        // that changes on human timescales.
        let now = Instant::now();
        if self
            .github_reference_scan
            .is_some_and(|last| now.duration_since(last) < self.github_reference_interval)
        {
            return;
        }
        self.github_reference_scan = Some(now);

        let Some(pane) = self.mux.as_ref().and_then(|mux| mux.focused_pane()) else {
            return;
        };
        let visible = pane.github_references();
        if visible.is_empty() {
            return;
        }
        let stale: Vec<u64> = visible
            .iter()
            .copied()
            .filter(|number| {
                self.github_reference_refreshed_at
                    .get(&(repository.clone(), *number))
                    .is_none_or(|last| now.duration_since(*last) >= REFERENCE_REVALIDATE_INTERVAL)
            })
            .collect();
        let numbers: Vec<u64> = self
            .github_reference_periodic_remaining
            .entry(repository.clone())
            .or_insert(stale)
            .iter()
            .copied()
            .take(crate::github::REFERENCE_BATCH)
            .collect();
        if numbers.is_empty() {
            self.github_reference_periodic_remaining.remove(&repository);
            return;
        }
        let periodic = true;
        let periodic_batch_len = numbers.len();
        let generations: HashMap<u64, u64> = numbers
            .iter()
            .map(|number| {
                (
                    *number,
                    self.issue_github_reference_generation(repository.clone(), *number),
                )
            })
            .collect();

        let (sender, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_repository = repository.clone();
        std::thread::spawn(move || {
            if let Ok(statuses) = crate::github::resolve_references(
                cwd,
                worker_repository.clone(),
                numbers,
                cancelled,
            ) {
                let _ = sender.send(ResolvedReferences {
                    repository: worker_repository,
                    statuses,
                    periodic,
                    periodic_batch_len,
                    generations,
                });
            }
        });
        self.github_reference_receiver = Some(receiver);
    }

    fn poll_github_references(&mut self) {
        let Some(receiver) = self.github_reference_receiver.as_ref() else {
            return;
        };
        match receiver.try_recv() {
            Ok(resolved) => {
                self.github_reference_receiver = None;
                self.github_reference_interval = REFERENCE_SCAN_INTERVAL;
                if resolved.periodic {
                    let completed = self
                        .github_reference_periodic_remaining
                        .get_mut(&resolved.repository)
                        .is_none_or(|remaining| {
                            let consumed = resolved.periodic_batch_len.min(remaining.len());
                            remaining.drain(..consumed);
                            remaining.is_empty()
                        });
                    if completed {
                        self.github_reference_periodic_remaining
                            .remove(&resolved.repository);
                    }
                }
                for (number, status) in resolved.statuses {
                    let key = (resolved.repository.clone(), number);
                    let captured = resolved.generations.get(&number).copied().unwrap_or(0);
                    let current = self
                        .github_reference_generations
                        .get(&key)
                        .copied()
                        .unwrap_or(0);
                    if current == captured {
                        self.github_references.insert(key, status);
                        self.github_reference_refreshed_at
                            .insert((resolved.repository.clone(), number), Instant::now());
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.github_reference_receiver = None;
                // The numbers stay unknown, so without a backoff a persistent
                // failure would mean a `gh` process every scan.
                self.github_reference_interval =
                    (self.github_reference_interval * 2).min(REFERENCE_SCAN_BACKOFF_LIMIT);
            }
        }
    }

    /// Open a link a pane showed, within what a click is allowed to do.
    ///
    /// See [`crate::links`] for why a file is revealed rather than launched, why an HTML
    /// page is the exception, and why every scheme but the web is refused.
    pub fn open_link(&mut self, raw: &str) {
        let target = match crate::links::classify(raw) {
            None => {
                // Names the target, cut to what a status line holds, so a refusal that
                // looks wrong can be reported with what was refused. Whatever the child
                // put there is shown, never interpreted: control characters are dropped.
                let shown: String = raw.chars().filter(|c| !c.is_control()).take(40).collect();
                self.status_message = Some(format!(
                    "Not opened: CST only follows web links and local files, not {shown}"
                ));
                return;
            }
            // Already open. Web links are drawn as real hyperlinks, so the terminal opened
            // this one itself — on the machine the user is sitting at, which over SSH is
            // the only right one. Windows Terminal also forwards the same click, so
            // opening it here as well would give every such click two browser tabs.
            Some(crate::links::Target::Web(_)) => return,
            Some(crate::links::Target::File(path)) if self.over_ssh => {
                self.status_message = Some(format!(
                    "Not opened: {} is on the machine CST is running on, not this one",
                    path.display()
                ));
                return;
            }
            Some(crate::links::Target::File(path)) => path,
        };
        #[cfg(test)]
        {
            self.opened_links.push(crate::links::Target::File(target));
        }
        #[cfg(not(test))]
        if let Err(error) = crate::links::open_file(&target) {
            self.status_message = Some(format!("Could not open link: {error}"));
        }
    }

    /// Show a picture over the attached view, given the paths a click on Copilot's
    /// image line might mean.
    ///
    /// The line may have wrapped, and where the break fell is a guess, so the pane offers
    /// every reading, shortest first; the first that names a file wins. A file that
    /// exists but will not decode, or a path that names nothing, is said so on the status
    /// line — naming the longest reading, which is the whole path as the user sees it.
    pub fn open_image(&mut self, candidates: &[PathBuf]) {
        let Some(path) = candidates
            .iter()
            .find(|path| path.is_file())
            .or(candidates.last())
        else {
            return;
        };
        if !path.is_file() {
            self.status_message = Some(format!("No picture at {}", path.display()));
            return;
        }
        match crate::image_viewer::ImageViewer::open(path, self.host_graphics) {
            Ok(viewer) => self.image_viewer = Some(viewer),
            Err(error) => self.status_message = Some(format!("Could not show picture: {error}")),
        }
    }

    pub fn close_image_viewer(&mut self) {
        if let Some(viewer) = self.image_viewer.take() {
            self.picture_left_on_screen |= viewer.left_pixels_on_screen();
        }
    }

    /// Open the box a message to every open session is typed in.
    pub fn open_broadcast(&mut self) {
        self.broadcast = Some(crate::broadcast::Composer::default());
    }

    /// Every session open here with whether a broadcast would reach it now, later or
    /// not at all, in tab order.
    fn broadcast_standings(&self) -> Vec<(String, String, crate::broadcast::Standing)> {
        let Some(mux) = self.mux.as_ref() else {
            return Vec::new();
        };
        mux.panes
            .iter()
            .map(|pane| {
                let facts = crate::broadcast::PaneFacts {
                    running: pane.is_running(),
                    blank: pane.is_blank(),
                    working: pane.is_working(),
                    waiting_on_user: pane.requires_user_action(),
                    user_draft: pane.has_user_draft(),
                    cst_text: pane.has_draft() && !pane.has_user_draft(),
                };
                (
                    pane.session_id.clone(),
                    pane.title.clone(),
                    crate::broadcast::standing(facts),
                )
            })
            .collect()
    }

    /// Where a broadcast would go if it were sent now, for the line under the box.
    pub fn broadcast_forecast(&self) -> crate::broadcast::Tally {
        let mut tally = crate::broadcast::Tally::default();
        for (_, title, standing) in self.broadcast_standings() {
            tally.add(&title, standing);
        }
        tally
    }

    /// Send what is in the box to every session that can take it, and close the box.
    ///
    /// Each session is judged again here rather than by what the box showed: one may
    /// have finished its turn, or started one, while the message was being typed.
    pub fn send_broadcast(&mut self) {
        let Some(text) = self
            .broadcast
            .as_ref()
            .and_then(|composer| crate::broadcast::message(&composer.text))
        else {
            // Enter on an empty box is not a wish to close it.
            return;
        };
        self.broadcast = None;
        let mut tally = crate::broadcast::Tally::default();
        for (session_id, title, standing) in self.broadcast_standings() {
            match standing {
                crate::broadcast::Standing::Send => {
                    // One session refusing the text must not cost the others theirs.
                    if self.inject_prompt(&session_id, &text).is_ok() {
                        tally.add(&title, standing);
                    } else {
                        tally.failed += 1;
                    }
                }
                crate::broadcast::Standing::Queue => {
                    self.broadcast_queue.push(crate::broadcast::Queued {
                        session_id,
                        text: text.clone(),
                        since: Instant::now(),
                    });
                    tally.add(&title, standing);
                }
                crate::broadcast::Standing::Skip(_) => tally.add(&title, standing),
            }
        }
        self.status_message = Some(tally.outcome());
    }

    /// Hand waiting broadcasts to the sessions that have become able to take them.
    ///
    /// A session that is still busy, or has since asked a question or been typed in,
    /// keeps its message waiting: it was promised one, and late is better than never
    /// while the news is still news. Only a closed tab, an exited session and
    /// [`crate::broadcast::PATIENCE`] running out end the wait, and each says so.
    pub fn flush_broadcasts(&mut self) -> bool {
        if self.broadcast_queue.is_empty() {
            return false;
        }
        let standings = self.broadcast_standings();
        let mut changed = false;
        // Sessions typed into in this pass. Their composer holds the text until a turn
        // takes it, which the pane only learns after this loop.
        let mut taken: Vec<String> = Vec::new();
        for queued in std::mem::take(&mut self.broadcast_queue) {
            let found = standings
                .iter()
                .find(|(session_id, _, _)| *session_id == queued.session_id);
            let Some((_, title, standing)) = found else {
                self.status_message = Some("Broadcast not delivered: a tab was closed".to_string());
                changed = true;
                continue;
            };
            let gave_up = |why: &str| format!("Broadcast not delivered to {title}: {why}");
            match standing {
                crate::broadcast::Standing::Send if !taken.contains(&queued.session_id) => {
                    if let Err(error) = self.inject_prompt(&queued.session_id, &queued.text) {
                        self.status_message = Some(gave_up(&error.to_string()));
                    } else {
                        taken.push(queued.session_id.clone());
                    }
                    changed = true;
                }
                crate::broadcast::Standing::Skip(crate::broadcast::Skip::Exited) => {
                    self.status_message = Some(gave_up("the session exited"));
                    changed = true;
                }
                _ if queued.since.elapsed() >= crate::broadcast::PATIENCE => {
                    self.status_message = Some(gave_up("it was never free to take it"));
                    changed = true;
                }
                _ => self.broadcast_queue.push(queued),
            }
        }
        changed
    }

    /// Open the list of what is running behind the focused session.
    pub fn open_background_popup(&mut self) {
        let Some((pane, session_id, root)) = self
            .mux
            .as_ref()
            .and_then(|mux| mux.focused_pane())
            .filter(|pane| pane.is_running())
            .map(|pane| (pane.id, pane.session_id.clone(), pane.child_process_id()))
        else {
            self.status_message = Some("Background work needs a running session".to_string());
            return;
        };
        // A tmux-backed pane's child is the tmux client; Copilot and everything it
        // started run under the tmux server, which is nobody's child here. Saying so
        // beats an empty list that reads as "nothing is running".
        let root = if self.session_is_tmux_backed(&session_id) {
            Err(
                "Processes of a tmux-backed session run inside tmux, where CST cannot list them."
                    .to_string(),
            )
        } else {
            root.ok_or_else(|| "This session's process could not be found.".to_string())
        };
        self.background_popup = Some(crate::background::Popup::open(pane, root));
    }

    /// The popup's rows as they stand now, or none when it is closed or its pane gone.
    pub fn background_rows(&self) -> Vec<crate::background::Row> {
        let Some(popup) = self.background_popup.as_ref() else {
            return Vec::new();
        };
        self.mux
            .as_ref()
            .and_then(|mux| mux.pane(popup.pane))
            .map(|pane| popup.rows(&pane.background, Instant::now()))
            .unwrap_or_default()
    }

    pub fn background_popup_move(&mut self, delta: isize) {
        let rows = self.background_rows();
        if let Some(popup) = self.background_popup.as_mut() {
            popup.move_selection(&rows, delta);
        }
    }

    /// Flip whether the selected row counts as work this session is waiting on.
    pub fn background_popup_toggle(&mut self) {
        let rows = self.background_rows();
        let Some(popup) = self.background_popup.as_mut() else {
            return;
        };
        let Some(row) = rows.get(popup.selected_index(&rows)) else {
            return;
        };
        popup.selected = Some(row.key.clone());
        let pane_id = popup.pane;
        let Some(pane) = self.mux.as_mut().and_then(|mux| mux.pane_mut(pane_id)) else {
            return;
        };
        let watching = match &row.key {
            crate::background::RowKey::Command(shell_id) => {
                pane.background.toggle_command(shell_id).unwrap_or(false)
            }
            crate::background::RowKey::Process(identity) => {
                pane.background.toggle_process(*identity, &row.label)
            }
        };
        self.status_message = Some(if watching {
            format!("Watching: {}", row.label)
        } else {
            format!("No longer watching: {}", row.label)
        });
    }

    /// List the session's processes again, for one started since the popup opened.
    pub fn background_popup_refresh(&mut self) {
        let selected = self
            .background_popup
            .as_ref()
            .and_then(|popup| popup.selected.clone());
        self.open_background_popup();
        if let Some(popup) = self.background_popup.as_mut() {
            popup.selected = selected;
        }
    }

    /// How many things the user is waiting on behind this session.
    pub fn background_watched_for(&self, session_id: &str) -> usize {
        self.mux
            .as_ref()
            .and_then(|mux| mux.pane_for_session(session_id).and_then(|id| mux.pane(id)))
            .map_or(0, |pane| pane.background.watched())
    }

    /// The tick's share of background work: take a process list that has arrived,
    /// close a popup whose session is gone, and notice marked processes that exited.
    ///
    /// Returns whether the screen needs drawing again.
    pub fn poll_background(&mut self) -> bool {
        let mut changed = false;
        if let Some(popup) = self.background_popup.as_mut() {
            changed |= popup.poll();
            let pane = popup.pane;
            let alive = self
                .mux
                .as_ref()
                .and_then(|mux| mux.pane(pane))
                .is_some_and(|pane| pane.is_running());
            if !alive {
                self.background_popup = None;
                changed = true;
            }
        }

        // Asking the system about a handful of pids is cheap, and still not worth
        // doing on every pass of a loop that can spin many times a second.
        if self.background_checked.elapsed() < Duration::from_secs(2) {
            return changed;
        }
        self.background_checked = Instant::now();
        // The ages on screen are text like any other, and nothing else repaints an
        // idle session: without this the status line would say "13s" for two days.
        let summary = self
            .mux
            .as_ref()
            .and_then(|mux| mux.focused_pane())
            .and_then(|pane| pane.background.summary(Instant::now()));
        if summary != self.background_summary_shown || self.background_popup.is_some() {
            self.background_summary_shown = summary;
            changed = true;
        }
        let attended = match self.view {
            View::Attached(id) if self.terminal_focused => Some(id),
            _ => None,
        };
        let mut finished = Vec::new();
        if let Some(mux) = self.mux.as_mut() {
            for pane in &mut mux.panes {
                if pane.background.processes().is_empty() {
                    continue;
                }
                let done = pane.background.reap(crate::background::process_is_running);
                if done.is_empty() {
                    continue;
                }
                // Nobody is told by Copilot that this ended; it does not know the
                // process was being waited on. So the tab says so until it is read.
                let watching = attended == Some(pane.id);
                if !watching {
                    pane.mark_unread();
                }
                for process in done {
                    finished.push((
                        pane.title.clone(),
                        pane.session_id.clone(),
                        process.label,
                        watching,
                    ));
                }
            }
        }
        for (title, session_id, label, watching) in finished {
            changed = true;
            // The process first: titles are sentences, and the bar cuts from the right.
            self.status_message = Some(format!("Background process finished: {label} ({title})"));
            // As with a turn that ends in front of the user: the line above is on the
            // screen they are looking at, and a ping on the phone as well is noise.
            if !watching {
                self.enqueue_notification(
                    NotificationKind::BackgroundDone,
                    title,
                    Some(&session_id),
                );
            }
        }
        changed
    }

    /// Web links in whatever panes are showing, to be drawn as real hyperlinks.
    pub fn visible_hyperlinks(&self) -> Vec<crate::ui::hyperlinks::HyperlinkRun> {
        let mut links: Vec<crate::ui::hyperlinks::HyperlinkRun> =
            match (self.view, self.mux.as_ref()) {
                (View::Attached(_), Some(mux)) => mux
                    .panes
                    .iter()
                    .filter(|pane| self.pane_on_screen(pane.id))
                    .flat_map(crate::mux::Pane::web_hyperlinks)
                    .collect(),
                _ => Vec::new(),
            };
        // The wizard's deep link is the one link CST itself draws. Clickable for the
        // same reason a pane's links are: it has to open on the machine the user is
        // sitting at, which over SSH only the outer terminal can do.
        links.extend(self.telegram_wizard_link.iter().cloned());
        links
    }

    pub fn inspect_github_item(&mut self, number: u64) {
        let Some(cwd) = self
            .mux
            .as_ref()
            .and_then(|mux| mux.focused_pane())
            .map(|pane| pane.cwd.clone())
        else {
            self.status_message = Some("The focused session has no working directory".to_string());
            return;
        };
        self.cancel_copilot_review();
        self.github_inspector = Some(GithubInspector::number_prompt_with_filter(
            self.config.github_comment_filter,
        ));
        self.start_github_request(cwd, number);
    }

    pub fn close_github_inspector(&mut self) {
        self.cancel_github_request();
        self.cancel_github_patches();
        self.cancel_copilot_review();
        self.github_inspector = None;
    }

    pub fn github_loading(&self) -> bool {
        self.github_inspector.as_ref().is_some_and(|inspector| {
            matches!(inspector.screen, GithubInspectorScreen::Loading)
                || inspector.copilot_review_status == CopilotReviewStatus::Requesting
        })
    }

    pub fn request_copilot_review(&mut self) {
        let Some((cwd, repository, number, request_id)) =
            self.github_inspector.as_ref().and_then(|inspector| {
                if !inspector.can_request_copilot_review()
                    || matches!(
                        inspector.copilot_review_status,
                        CopilotReviewStatus::Requesting | CopilotReviewStatus::Requested
                    )
                {
                    return None;
                }
                let item = inspector.ready_item()?;
                Some((
                    inspector.request_cwd.clone(),
                    item.common().repository.clone(),
                    item.common().number,
                    inspector.request_id,
                ))
            })
        else {
            return;
        };
        let Some(cwd) = cwd else {
            if let Some(inspector) = self.github_inspector.as_mut() {
                inspector.copilot_review_status = CopilotReviewStatus::Failed(
                    "The inspected pull request has no working directory".to_string(),
                );
            }
            return;
        };

        self.cancel_copilot_review();
        if let Some(inspector) = self.github_inspector.as_mut() {
            inspector.copilot_review_status = CopilotReviewStatus::Requesting;
        }
        let (sender, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        std::thread::spawn(move || {
            let result =
                crate::github::request_copilot_review(cwd, repository, number, worker_cancelled);
            let _ = sender.send(GithubReviewResult { request_id, result });
        });
        self.github_review_receiver = Some(receiver);
        self.github_review_cancel = Some(cancelled);
    }

    pub fn submit_github_number(&mut self) {
        let spec = {
            let Some(inspector) = self.github_inspector.as_mut() else {
                return;
            };
            match crate::github::parse_item_spec(&inspector.input) {
                Ok(spec) => spec,
                Err(error) => {
                    inspector.prompt_error = Some(error);
                    return;
                }
            }
        };
        let Some(cwd) = self
            .mux
            .as_ref()
            .and_then(|mux| mux.focused_pane())
            .map(|pane| pane.cwd.clone())
        else {
            if let Some(inspector) = self.github_inspector.as_mut() {
                inspector.prompt_error =
                    Some("The focused session has no working directory".to_string());
            }
            return;
        };
        self.start_github_request_with_kind(cwd, spec.number, spec.kind);
    }

    pub fn retry_github_request(&mut self) {
        let Some((cwd, number, lookup_kind)) =
            self.github_inspector.as_ref().and_then(|inspector| {
                let lookup_kind = if inspector.lookup_kind == crate::github::GithubLookupKind::Auto
                {
                    inspector
                        .ready_item()
                        .map(GithubItem::cache_kind)
                        .unwrap_or(inspector.lookup_kind)
                } else {
                    inspector.lookup_kind
                };
                Some((
                    inspector.request_cwd.clone()?,
                    inspector.number?,
                    lookup_kind,
                ))
            })
        else {
            return;
        };
        // An explicit retry should not hand back the copy the user is trying to
        // get away from.
        self.forget_cached_github_item(&cwd, number, lookup_kind);
        self.start_github_request_with_kind(cwd, number, lookup_kind);
    }

    fn forget_cached_github_item(
        &mut self,
        cwd: &Path,
        number: u64,
        lookup_kind: crate::github::GithubLookupKind,
    ) {
        let Some(repository) = self.github_repositories.get(cwd).cloned().flatten() else {
            return;
        };
        self.github_cache.retain(|entry| {
            entry.number != number
                || entry.repository != repository
                || (lookup_kind != crate::github::GithubLookupKind::Auto
                    && entry.lookup_kind != lookup_kind)
        });
    }

    fn cached_github_item(
        &self,
        cwd: &Path,
        number: u64,
        lookup_kind: crate::github::GithubLookupKind,
    ) -> Option<&GithubItem> {
        let repository = self.github_repositories.get(cwd)?.as_ref()?;
        self.github_cache
            .iter()
            .rev()
            .find(|entry| {
                entry.number == number
                    && &entry.repository == repository
                    && (entry.lookup_kind == lookup_kind
                        || (lookup_kind == crate::github::GithubLookupKind::Auto
                            && entry.lookup_kind
                                == crate::github::GithubLookupKind::IssueOrPullRequest))
            })
            .map(|entry| &entry.item)
    }

    fn store_github_item(&mut self, repository: crate::github::RepositoryRef, item: GithubItem) {
        let lookup_kind = item.cache_kind();
        self.store_github_item_for(repository, item, lookup_kind);
    }

    fn store_github_item_for(
        &mut self,
        repository: crate::github::RepositoryRef,
        item: GithubItem,
        lookup_kind: crate::github::GithubLookupKind,
    ) {
        let number = item.common().number;
        self.github_cache.retain(|entry| {
            entry.number != number
                || entry.repository != repository
                || entry.lookup_kind != lookup_kind
        });
        self.github_cache.push(CachedGithubItem {
            repository,
            number,
            lookup_kind,
            item,
        });
        if self.github_cache.len() > GITHUB_CACHE_LIMIT {
            self.github_cache.remove(0);
        }
    }

    fn store_fetched_github_item(
        &mut self,
        repository: crate::github::RepositoryRef,
        item: GithubItem,
        lookup_kind: crate::github::GithubLookupKind,
        request_generation: Option<u64>,
    ) {
        let number = item.common().number;
        let key = (repository.clone(), number);
        let generation = request_generation
            .unwrap_or_else(|| self.issue_github_reference_generation(repository.clone(), number));
        if self.github_reference_generations.get(&key) == Some(&generation) {
            let status = item.reference_status();
            let authoritative = match lookup_kind {
                crate::github::GithubLookupKind::Auto => Some(status),
                crate::github::GithubLookupKind::IssueOrPullRequest
                | crate::github::GithubLookupKind::Discussion => {
                    match self.github_references.get(&key).copied().flatten() {
                        Some(existing)
                            if existing.kind == crate::github::ReferenceKind::Ambiguous =>
                        {
                            Some(existing)
                        }
                        Some(existing) if existing.kind != status.kind => {
                            Some(crate::github::ReferenceStatus {
                                kind: crate::github::ReferenceKind::Ambiguous,
                                state: existing.state,
                            })
                        }
                        Some(_) => Some(status),
                        None => None,
                    }
                }
            };
            if let Some(status) = authoritative {
                self.github_references.insert(key, Some(status));
                self.github_reference_refreshed_at
                    .insert((repository.clone(), number), Instant::now());
            }
        }
        self.store_github_item_for(repository, item, lookup_kind);
    }

    fn issue_github_reference_generation(
        &mut self,
        repository: crate::github::RepositoryRef,
        number: u64,
    ) -> u64 {
        let generation = self.next_github_reference_generation;
        self.next_github_reference_generation = generation.wrapping_add(1).max(1);
        self.github_reference_generations
            .insert((repository, number), generation);
        generation
    }

    fn start_github_request(&mut self, cwd: PathBuf, number: u64) {
        self.start_github_request_with_kind(cwd, number, crate::github::GithubLookupKind::Auto);
    }

    fn start_github_request_with_kind(
        &mut self,
        cwd: PathBuf,
        number: u64,
        lookup_kind: crate::github::GithubLookupKind,
    ) {
        if lookup_kind == crate::github::GithubLookupKind::Auto {
            let issue_or_pull_request = self
                .cached_github_item(
                    &cwd,
                    number,
                    crate::github::GithubLookupKind::IssueOrPullRequest,
                )
                .cloned();
            let discussion = self
                .cached_github_item(&cwd, number, crate::github::GithubLookupKind::Discussion)
                .cloned();
            if let (Some(issue_or_pull_request), Some(discussion)) =
                (issue_or_pull_request, discussion)
            {
                let comment_filter = self.config.github_comment_filter;
                let inspector = self.github_inspector.get_or_insert_with(|| {
                    GithubInspector::number_prompt_with_filter(comment_filter)
                });
                inspector.request_cwd = Some(cwd.clone());
                inspector.number = Some(number);
                inspector.lookup_kind = lookup_kind;
                inspector.screen = GithubInspectorScreen::Choose {
                    issue_or_pull_request: Box::new(issue_or_pull_request),
                    discussion: Box::new(discussion),
                };
                inspector.reset_navigation();
                self.spawn_github_request(cwd, number, lookup_kind, true);
                return;
            }
        }
        // A cached copy goes on screen straight away, and is checked for
        // staleness in the background rather than making the user wait.
        if let Some(item) = self.cached_github_item(&cwd, number, lookup_kind).cloned() {
            self.show_github_item(cwd, number, lookup_kind, item);
            return;
        }
        self.spawn_github_request(cwd, number, lookup_kind, false);
    }

    /// Put an already-known item on screen and quietly check it is current.
    fn show_github_item(
        &mut self,
        cwd: PathBuf,
        number: u64,
        lookup_kind: crate::github::GithubLookupKind,
        item: GithubItem,
    ) {
        let comment_filter = self.config.github_comment_filter;
        let inspector = self
            .github_inspector
            .get_or_insert_with(|| GithubInspector::number_prompt_with_filter(comment_filter));
        inspector.prompt_error = None;
        inspector.request_cwd = Some(cwd.clone());
        inspector.number = Some(number);
        inspector.lookup_kind = lookup_kind;
        inspector.screen = GithubInspectorScreen::Ready(item);
        inspector.reset_navigation();
        inspector.select_first_tree_file();
        self.spawn_github_request(cwd, number, lookup_kind, true);
    }

    fn spawn_github_request(
        &mut self,
        cwd: PathBuf,
        number: u64,
        lookup_kind: crate::github::GithubLookupKind,
        revalidation: bool,
    ) {
        self.cancel_github_request();
        let request_id = self.next_github_request_id;
        self.next_github_request_id = self.next_github_request_id.wrapping_add(1).max(1);
        let (sender, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker_cwd = cwd.clone();
        let known_repository = self.github_repositories.get(&cwd).cloned().flatten();
        let reference_generation = known_repository
            .as_ref()
            .map(|repository| self.issue_github_reference_generation(repository.clone(), number));
        std::thread::spawn(move || {
            let result = crate::github::fetch_item_with_kind(
                worker_cwd,
                crate::github::GithubItemSpec {
                    number,
                    kind: lookup_kind,
                },
                known_repository,
                worker_cancelled,
            );
            let _ = sender.send(GithubLoadResult {
                request_id,
                result,
                lookup_kind,
                revalidation,
                reference_generation,
            });
        });

        let comment_filter = self.config.github_comment_filter;
        let inspector = self
            .github_inspector
            .get_or_insert_with(|| GithubInspector::number_prompt_with_filter(comment_filter));
        inspector.request_id = request_id;
        if !revalidation {
            inspector.screen = GithubInspectorScreen::Loading;
            inspector.prompt_error = None;
            inspector.request_cwd = Some(cwd);
            inspector.number = Some(number);
            inspector.lookup_kind = lookup_kind;
            inspector.reset_navigation();
        }
        self.github_request_receiver = Some(receiver);
        self.github_request_cancel = Some(cancelled);
    }

    fn cancel_github_request(&mut self) {
        if let Some(cancelled) = self.github_request_cancel.take() {
            cancelled.store(true, Ordering::Release);
        }
        self.github_request_receiver = None;
    }

    pub fn poll_github(&mut self) {
        self.poll_github_repository();
        self.poll_github_references();
        self.poll_github_item();
        self.poll_github_patches();
        self.poll_copilot_review();
    }

    fn poll_github_item(&mut self) {
        let Some(receiver) = self.github_request_receiver.as_ref() else {
            return;
        };
        match receiver.try_recv() {
            Ok(result) => {
                self.github_request_receiver = None;
                self.github_request_cancel = None;
                self.apply_github_result(result);
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.github_request_receiver = None;
                self.github_request_cancel = None;
                if let Some(inspector) = self.github_inspector.as_mut() {
                    if matches!(inspector.screen, GithubInspectorScreen::Loading) {
                        inspector.screen = GithubInspectorScreen::Error(
                            "GitHub loader stopped before returning a result".to_string(),
                        );
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn apply_github_result(&mut self, result: GithubLoadResult) {
        let stale = self
            .github_inspector
            .as_ref()
            .is_none_or(|inspector| inspector.request_id != result.request_id);
        if stale {
            return;
        }

        let fetched = match result.result {
            Ok(fetched) => fetched,
            Err(error) => {
                // A failed background check leaves the copy on screen alone; the
                // user did not ask for it and cannot act on it.
                if !result.revalidation {
                    if let Some(inspector) = self.github_inspector.as_mut() {
                        inspector.screen = GithubInspectorScreen::Error(error.to_string());
                    }
                }
                return;
            }
        };

        if let Some(cwd) = self
            .github_inspector
            .as_ref()
            .and_then(|inspector| inspector.request_cwd.clone())
        {
            self.github_repositories
                .insert(cwd, Some(fetched.repository.clone()));
        }

        if result.revalidation
            && result.lookup_kind == crate::github::GithubLookupKind::Auto
            && !fetched.discussion_checked
        {
            self.store_fetched_github_item(
                fetched.repository,
                fetched.item,
                crate::github::GithubLookupKind::IssueOrPullRequest,
                result.reference_generation,
            );
            return;
        }

        if let GithubItem::Ambiguous {
            issue_or_pull_request,
            discussion,
        } = &fetched.item
        {
            let number = issue_or_pull_request.common().number;
            let key = (fetched.repository.clone(), number);
            let generation = result.reference_generation.unwrap_or_else(|| {
                self.issue_github_reference_generation(fetched.repository.clone(), number)
            });
            if self.github_reference_generations.get(&key) == Some(&generation) {
                self.github_references.insert(
                    key,
                    Some(crate::github::ReferenceStatus {
                        kind: crate::github::ReferenceKind::Ambiguous,
                        state: issue_or_pull_request.reference_status().state,
                    }),
                );
            }
            self.store_github_item_for(
                fetched.repository.clone(),
                issue_or_pull_request.as_ref().clone(),
                crate::github::GithubLookupKind::IssueOrPullRequest,
            );
            self.store_github_item_for(
                fetched.repository,
                discussion.as_ref().clone(),
                crate::github::GithubLookupKind::Discussion,
            );
            let refreshed_selection = result
                .revalidation
                .then(|| {
                    self.github_inspector.as_ref().and_then(|inspector| {
                        let shown = inspector.ready_item()?;
                        let refreshed = match inspector.lookup_kind {
                            crate::github::GithubLookupKind::IssueOrPullRequest => {
                                issue_or_pull_request.as_ref()
                            }
                            crate::github::GithubLookupKind::Discussion => discussion.as_ref(),
                            crate::github::GithubLookupKind::Auto => return None,
                        };
                        (shown.common().updated_at != refreshed.common().updated_at)
                            .then(|| (*refreshed).clone())
                    })
                })
                .flatten();
            if let Some(refreshed) = refreshed_selection {
                if let Some(inspector) = self.github_inspector.as_mut() {
                    inspector.screen = GithubInspectorScreen::Ready(refreshed);
                    inspector.reset_navigation();
                }
            } else if !result.revalidation
                || self.github_inspector.as_ref().is_some_and(|inspector| {
                    inspector.lookup_kind == crate::github::GithubLookupKind::Auto
                        || !matches!(inspector.screen, GithubInspectorScreen::Ready(_))
                })
            {
                if let Some(inspector) = self.github_inspector.as_mut() {
                    inspector.screen = GithubInspectorScreen::Choose {
                        issue_or_pull_request: issue_or_pull_request.clone(),
                        discussion: discussion.clone(),
                    };
                    inspector.reset_navigation();
                }
            }
            return;
        }

        if result.revalidation {
            let unchanged = self
                .github_inspector
                .as_ref()
                .and_then(|inspector| inspector.ready_item())
                .is_some_and(|shown| shown.common().updated_at == fetched.item.common().updated_at);
            self.store_fetched_github_item(
                fetched.repository,
                fetched.item.clone(),
                result.lookup_kind,
                result.reference_generation,
            );
            // Redrawing an identical item would throw away the user's scroll
            // position and any diffs already fetched.
            if unchanged {
                return;
            }
        } else {
            self.store_fetched_github_item(
                fetched.repository,
                fetched.item.clone(),
                result.lookup_kind,
                result.reference_generation,
            );
        }

        let Some(inspector) = self.github_inspector.as_mut() else {
            return;
        };
        inspector.screen = GithubInspectorScreen::Ready(fetched.item);
        inspector.select_first_tree_file();
        inspector.reset_navigation();
    }

    pub fn choose_github_item(&mut self, kind: crate::github::GithubLookupKind) {
        let Some(item) = self
            .github_inspector
            .as_mut()
            .and_then(|inspector| inspector.choose_item(kind))
        else {
            return;
        };
        if let Some(repository) = self
            .github_inspector
            .as_ref()
            .and_then(|inspector| inspector.request_cwd.as_ref())
            .and_then(|cwd| self.github_repositories.get(cwd))
            .cloned()
            .flatten()
        {
            self.store_github_item_for(repository, item, kind);
        }
    }

    /// True while the inspector is showing a pull request's Files tab.
    pub fn github_files_tab_active(&self) -> bool {
        self.github_inspector.as_ref().is_some_and(|inspector| {
            inspector.tab == GithubTab::Files
                && inspector
                    .ready_item()
                    .is_some_and(|item| item.is_pull_request())
        })
    }

    /// True while the diffs for the pull request on screen are still arriving.
    #[cfg(test)]
    pub fn github_patches_loading(&self) -> bool {
        self.github_patch_receiver.is_some()
    }

    /// Fetch diffs for the pull request on screen, unless that is already done.    ///
    /// The single-call loader lists changed files without their patches, so the
    /// Files tab asks for them the first time it is opened.
    pub fn ensure_github_patches(&mut self) {
        let Some(inspector) = self.github_inspector.as_ref() else {
            return;
        };
        let (Some(cwd), Some(number)) = (inspector.request_cwd.clone(), inspector.number) else {
            return;
        };
        let needed = inspector.ready_item().is_some_and(|item| match item {
            GithubItem::PullRequest(pull) => !pull.patches_loaded && !pull.files.is_empty(),
            GithubItem::Issue(_) | GithubItem::Discussion(_) | GithubItem::Ambiguous { .. } => {
                false
            }
        });
        if !needed || self.github_patch_receiver.is_some() {
            return;
        }
        let Some(repository) = self.github_repositories.get(&cwd).cloned().flatten() else {
            return;
        };

        let request_id = inspector.request_id;
        let (sender, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        std::thread::spawn(move || {
            let result = crate::github::fetch_patches(cwd, repository, number, worker_cancelled);
            let _ = sender.send(GithubPatchResult { request_id, result });
        });
        self.github_patch_receiver = Some(receiver);
        self.github_patch_cancel = Some(cancelled);
    }

    fn poll_github_patches(&mut self) {
        let Some(receiver) = self.github_patch_receiver.as_ref() else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.github_patch_receiver = None;
                self.github_patch_cancel = None;
                return;
            }
        };
        self.github_patch_receiver = None;
        self.github_patch_cancel = None;

        let Ok(patches) = result.result else {
            // Leaving `patches_loaded` false lets opening the tab try again.
            return;
        };
        let Some(inspector) = self.github_inspector.as_mut() else {
            return;
        };
        if inspector.request_id != result.request_id {
            return;
        }
        let GithubInspectorScreen::Ready(GithubItem::PullRequest(pull)) = &mut inspector.screen
        else {
            return;
        };
        let patches: std::collections::HashMap<String, Option<String>> =
            patches.into_iter().collect();
        for file in &mut pull.files {
            if let Some(patch) = patches.get(&file.path) {
                file.patch = patch.clone();
            }
        }
        pull.patches_loaded = true;
        inspector.diff_render_cache = None;

        let repository = pull.common.repository.clone();
        let item = GithubItem::PullRequest(pull.clone());
        self.store_github_item(repository, item);
    }

    fn cancel_github_patches(&mut self) {
        if let Some(cancelled) = self.github_patch_cancel.take() {
            cancelled.store(true, Ordering::Release);
        }
        self.github_patch_receiver = None;
    }

    fn poll_copilot_review(&mut self) {
        let Some(receiver) = self.github_review_receiver.as_ref() else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.github_review_receiver = None;
                self.github_review_cancel = None;
                if let Some(inspector) = self.github_inspector.as_mut() {
                    if inspector.copilot_review_status == CopilotReviewStatus::Requesting {
                        inspector.copilot_review_status = CopilotReviewStatus::Failed(
                            "Copilot review requester stopped before returning a result"
                                .to_string(),
                        );
                    }
                }
                return;
            }
        };
        self.github_review_receiver = None;
        self.github_review_cancel = None;
        self.apply_copilot_review_result(result);
    }

    fn apply_copilot_review_result(&mut self, result: GithubReviewResult) {
        let Some(inspector) = self.github_inspector.as_mut() else {
            return;
        };
        if inspector.request_id != result.request_id {
            return;
        }
        inspector.copilot_review_status = match result.result {
            Ok(()) => CopilotReviewStatus::Requested,
            Err(error) => CopilotReviewStatus::Failed(error.to_string()),
        };
    }

    fn cancel_copilot_review(&mut self) {
        if let Some(cancelled) = self.github_review_cancel.take() {
            cancelled.store(true, Ordering::Release);
        }
        self.github_review_receiver = None;
    }

    pub fn attached_scratchpad_visible(&self) -> bool {
        matches!(self.view, View::Attached(id) if self.scratchpad_owner == Some(id)
            && self.scratchpad_open.contains(&id))
            && self.scratchpad.is_some()
    }

    pub fn attached_terminal_visible(&self) -> bool {
        matches!(self.view, View::Attached(id) if self.terminal_owner == Some(id)
            && self.terminal_open.contains(&id))
            && self.terminal.is_visible()
    }

    /// Whether the scratchpad column is on screen, which in a split is not the same as
    /// the focused session having a scratchpad.
    ///
    /// Inside a split the column stays while any visible session has one open, and
    /// shows a placeholder for a session that does not. Otherwise moving focus between
    /// splits would add and remove the column, and every Copilot on screen would
    /// reflow to the new width each time.
    pub fn scratchpad_dock_visible(&self) -> bool {
        self.attached_scratchpad_visible() || self.split_has_panel_open(&self.scratchpad_open)
    }

    /// The terminal strip's counterpart to [`Self::scratchpad_dock_visible`].
    pub fn terminal_dock_visible(&self) -> bool {
        self.attached_terminal_visible() || self.split_has_panel_open(&self.terminal_open)
    }

    fn split_has_panel_open(&self, open: &HashSet<crate::mux::PaneId>) -> bool {
        matches!(self.view, View::Attached(_))
            && self
                .mux
                .as_ref()
                .and_then(crate::mux::MuxState::visible_layout)
                .is_some_and(|layout| layout.panes().iter().any(|id| open.contains(id)))
    }

    /// Where everything goes while attached. The one place this is decided, so the
    /// frame that is drawn and the sizes the sessions are given cannot disagree.
    pub fn attached_layout(&self, area: Rect) -> crate::ui::AttachedLayout {
        let mux = self.mux.as_ref();
        self.layout_for(
            area,
            mux.and_then(crate::mux::MuxState::visible_layout),
            mux.and_then(|mux| mux.focused),
            (self.scratchpad_dock_visible(), self.terminal_dock_visible()),
            (
                self.attached_scratchpad_visible(),
                self.attached_terminal_visible(),
            ),
        )
    }

    /// How a tab would be laid out if it were brought on screen now, zoom aside, for
    /// sizing the sessions in it. Sized in advance, switching to a tab — or unzooming
    /// one — never makes Copilot reflow.
    pub fn background_layout(
        &self,
        area: Rect,
        window: &crate::mux::Window,
    ) -> crate::ui::AttachedLayout {
        let panes = window.layout.panes();
        let docks = (
            panes.iter().any(|id| self.scratchpad_open.contains(id)),
            panes.iter().any(|id| self.terminal_open.contains(id)),
        );
        self.layout_for(
            area,
            window.is_split().then_some(&window.layout),
            Some(window.last_focused),
            docks,
            docks,
        )
    }

    /// `split_docks` apply while `layout` fits, `own_docks` if it falls back to the
    /// focused session alone — a lone chat shows only its own panels.
    fn layout_for(
        &self,
        area: Rect,
        layout: Option<&crate::mux::LayoutNode>,
        focused: Option<crate::mux::PaneId>,
        split_docks: (bool, bool),
        own_docks: (bool, bool),
    ) -> crate::ui::AttachedLayout {
        let tabs = self.tab_bar_visible();
        let collapsed = layout.is_some();
        if let (Some(layout), Some(focused)) = (layout, focused) {
            let (scratchpad, terminal) = split_docks;
            let fitted = crate::ui::docks_fitted_to_split(
                area,
                tabs,
                scratchpad,
                terminal,
                self.dock_sizes,
                layout,
            );
            for sizes in [self.dock_sizes, fitted] {
                if let Some(attached) = crate::ui::attached_split_layout(
                    area, scratchpad, terminal, tabs, sizes, layout, focused,
                ) {
                    return attached;
                }
            }
        }
        // No split, or one the window is too small for. Either way only the focused
        // session is drawn, with only its own panels.
        let mut layout =
            crate::ui::attached_layout_sized(area, own_docks.0, own_docks.1, tabs, self.dock_sizes);
        layout.split_collapsed = collapsed;
        if let Some(focused) = focused {
            layout.chats = vec![crate::ui::ChatSlot {
                pane: focused,
                area: layout.chat,
                borders: layout.chat_borders,
            }];
        }
        layout
    }

    /// Lay the attached screen out again now rather than at the next frame.
    ///
    /// Anything that reads geometry back — a resize step, a click — sees the last
    /// frame's. Several keys can arrive before that frame is drawn, and each would
    /// then start from the same stale sizes and undo the one before it; three presses
    /// of a resize key moved a divider one step. Calling this after changing the
    /// layout keeps the record current between frames.
    pub fn refresh_workspace_areas(&mut self) {
        let screen = self.workspace_areas.screen;
        if matches!(self.view, View::Attached(_)) && !screen.is_empty() {
            self.workspace_areas = WorkspaceAreas::from_layout(&self.attached_layout(screen));
        }
    }

    /// Whether the user can see this session right now — the attached one, or any
    /// other sharing the screen with it in a split.
    pub fn pane_on_screen(&self, id: crate::mux::PaneId) -> bool {
        match self.view {
            View::Attached(attached) => {
                attached == id
                    || self
                        .workspace_areas
                        .chats
                        .iter()
                        .any(|slot| slot.pane == id)
            }
            View::List => false,
        }
    }

    pub fn collapse_stopped_terminals(&mut self) {
        let stopped: HashSet<String> = self.terminal.stopped_session_ids().into_iter().collect();
        if stopped.is_empty() {
            return;
        }

        let open_stopped_panels: Vec<(crate::mux::PaneId, String)> = self
            .mux
            .as_ref()
            .map(|mux| {
                mux.panes
                    .iter()
                    .filter_map(|pane| {
                        let session_id = &pane.session_id;
                        (self.terminal_open.contains(&pane.id) && stopped.contains(session_id))
                            .then(|| (pane.id, session_id.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default();

        for (pane_id, session_id) in &open_stopped_panels {
            self.remember_terminal_panel(*pane_id, session_id, false);
        }

        let active_stopped = self
            .terminal
            .active_session_id()
            .is_some_and(|session_id| stopped.contains(session_id));
        if active_stopped {
            self.terminal.hide();
            self.terminal_owner = None;
            if self.workspace_focus == WorkspaceFocus::Terminal {
                self.workspace_focus = WorkspaceFocus::Chat;
            }
        }
    }

    pub fn forget_workspace_panels(&mut self, pane_id: crate::mux::PaneId) -> bool {
        if self.scratchpad_owner == Some(pane_id) {
            if let Some(error) = self
                .scratchpad
                .as_mut()
                .and_then(|scratchpad| scratchpad.save().err())
            {
                self.status_message = Some(format!("Scratchpad save failed: {error}"));
                return false;
            }
            self.scratchpad = None;
            self.scratchpad_owner = None;
        }
        self.scratchpad_open.remove(&pane_id);

        if self.terminal_owner == Some(pane_id) {
            self.terminal.hide();
            self.terminal_owner = None;
        }
        self.terminal_open.remove(&pane_id);
        true
    }

    pub fn remember_scratchpad_panel(
        &mut self,
        pane_id: crate::mux::PaneId,
        session_id: &str,
        open: bool,
    ) {
        if open {
            self.scratchpad_open.insert(pane_id);
        } else {
            self.scratchpad_open.remove(&pane_id);
        }
        if self.workspace_state_enabled {
            if let Err(error) = workspace_state::set_scratchpad_open_in(
                &self.workspace_state_root,
                session_id,
                open,
            ) {
                self.status_message = Some(format!("Cannot save workspace state: {error}"));
            }
        }
    }

    pub fn remember_terminal_panel(
        &mut self,
        pane_id: crate::mux::PaneId,
        session_id: &str,
        open: bool,
    ) {
        if open {
            self.terminal_open.insert(pane_id);
        } else {
            self.terminal_open.remove(&pane_id);
        }
        if self.workspace_state_enabled {
            if let Err(error) =
                workspace_state::set_terminal_open_in(&self.workspace_state_root, session_id, open)
            {
                self.status_message = Some(format!("Cannot save workspace state: {error}"));
            }
        }
    }

    fn restore_workspace_panels(&mut self, pane_id: crate::mux::PaneId, session_id: &str) {
        if !self.workspace_state_enabled {
            return;
        }
        match workspace_state::load_in(&self.workspace_state_root, session_id) {
            Ok(state) => {
                if state.scratchpad_open {
                    self.scratchpad_open.insert(pane_id);
                }
                if state.terminal_open {
                    self.terminal_open.insert(pane_id);
                }
            }
            Err(error) => {
                self.status_message = Some(format!("Cannot restore workspace state: {error}"));
            }
        }
    }

    #[cfg(test)]
    pub fn disable_workspace_state_persistence(&mut self) {
        self.workspace_state_enabled = false;
    }

    /// Write the user config, unless a test has opted out of touching real files.
    fn save_config(&mut self) -> anyhow::Result<()> {
        if !self.config_persistence_enabled {
            return Ok(());
        }
        let Some(expected) = self.applied_config_revision else {
            anyhow::bail!(
                "Global settings have no valid loaded revision; current file was not overwritten"
            );
        };
        match config::save_if_revision(
            &self.global_config_path,
            Some(expected),
            &self.persistable_config(),
        )? {
            config::ConfigSaveOutcome::Saved(revision) => {
                self.set_applied_config_revision(revision);
                Ok(())
            }
            config::ConfigSaveOutcome::Changed => {
                self.config_reload_pending = true;
                anyhow::bail!("Global settings changed in another instance; reload and retry")
            }
        }
    }

    pub(crate) fn save_global_settings(&mut self) -> anyhow::Result<()> {
        if !self.config_persistence_enabled {
            return Ok(());
        }
        let Some(expected) = self.settings_config_revision else {
            match config::load_existing_base_config_with_revision(&self.global_config_path)? {
                Some((mut persisted, revision)) => {
                    persisted.snippets = self.config.snippets.clone();
                    self.adopt_persisted_config(persisted);
                    self.set_applied_config_revision(revision);
                    self.settings_config_revision = Some(revision);
                    self.config_reload_pending = false;
                    self.theme_save_reloaded_external = true;
                    anyhow::bail!(
                        "Reloaded restored global settings instead of overwriting them; review and save again"
                    );
                }
                None => anyhow::bail!(
                    "Global settings file is temporarily unavailable; current values were not overwritten"
                ),
            }
        };
        match config::save_if_revision(
            &self.global_config_path,
            Some(expected),
            &self.persistable_config(),
        )? {
            config::ConfigSaveOutcome::Saved(revision) => {
                self.set_applied_config_revision(revision);
                self.settings_config_revision = Some(revision);
                self.config_reload_pending = false;
                Ok(())
            }
            config::ConfigSaveOutcome::Changed => {
                let Some((mut persisted, revision)) =
                    config::load_existing_base_config_with_revision(&self.global_config_path)?
                else {
                    self.config_reload_pending = true;
                    self.settings_config_revision = None;
                    anyhow::bail!(
                        "Global settings file is temporarily unavailable; current values were not overwritten"
                    );
                };
                persisted.snippets = self.config.snippets.clone();
                self.adopt_persisted_config(persisted);
                self.set_applied_config_revision(revision);
                self.settings_config_revision = Some(revision);
                self.config_reload_pending = false;
                self.theme_save_reloaded_external = true;
                anyhow::bail!(
                    "Global settings changed in another instance; reloaded them instead of overwriting"
                );
            }
        }
    }

    #[cfg(test)]
    pub fn disable_config_persistence(&mut self) {
        self.config_persistence_enabled = false;
    }

    #[cfg(test)]
    fn set_global_config_path(&mut self, path: PathBuf) {
        self.global_config_path = path;
    }

    #[cfg(test)]
    fn set_workspace_state_root(&mut self, root: PathBuf) {
        self.workspace_state_root = root;
    }

    pub fn selected_session(&self) -> Option<&Session> {
        self.filtered_indices
            .get(self.selected)
            .and_then(|&idx| self.sessions.get(idx))
    }

    pub fn selected_real_index(&self) -> Option<usize> {
        self.filtered_indices.get(self.selected).copied()
    }

    fn refresh_live_pane_sessions(&mut self) {
        let session_ids: Vec<String> = self
            .mux
            .as_ref()
            .map(|mux| {
                mux.panes
                    .iter()
                    .map(|pane| pane.session_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let mut refreshed = Vec::new();
        for session_id in session_ids {
            match crate::session::loader::load_session(&self.copilot_home, &session_id) {
                Ok(Some(session)) => refreshed.push(session),
                Ok(None) => {}
                Err(error) => {
                    self.status_message =
                        Some(format!("Cannot refresh session {session_id}: {error}"));
                }
            }
        }
        self.merge_session_metadata(refreshed);
    }

    fn merge_session_metadata(&mut self, sessions: Vec<Session>) {
        if sessions.is_empty() {
            return;
        }

        let selected_id = self.selected_session().map(|session| session.id.clone());
        for session in sessions {
            self.note_session_changed(&session.id);
            if let Some(index) = self
                .sessions
                .iter()
                .position(|existing| existing.id == session.id)
            {
                let old = std::mem::replace(&mut self.sessions[index], session);
                carry_session_details(&mut self.sessions[index], old);
            } else {
                self.sessions.push(session);
            }
        }

        self.rebuild_unique_projects();
        self.sort_sessions();
        if let Some(session_id) = selected_id {
            self.focus_session(&session_id);
        }
    }

    pub fn track_external_session(&mut self, session_id: String) {
        let now = Instant::now();
        let selection_at_launch = self.selected_session().map(|session| session.id.clone());
        self.pending_external_sessions.insert(
            session_id,
            PendingExternalSession {
                next_attempt: now,
                deadline: now + Duration::from_secs(60),
                selection_at_launch,
            },
        );
    }

    pub fn poll_external_sessions(&mut self) {
        let now = Instant::now();
        let due: Vec<String> = self
            .pending_external_sessions
            .iter()
            .filter(|(_, pending)| pending.next_attempt <= now)
            .map(|(session_id, _)| session_id.clone())
            .collect();
        for session_id in due {
            match crate::session::loader::load_session(&self.copilot_home, &session_id) {
                Ok(Some(session)) => {
                    let pending = self.pending_external_sessions.remove(&session_id);
                    // Copilot can take many seconds to write its metadata. If the user
                    // has moved on in the meantime, yanking the selection back to the
                    // launched session would undo what they just did.
                    let selection_untouched = pending.is_some_and(|pending| {
                        self.selected_session().map(|session| session.id.as_str())
                            == pending.selection_at_launch.as_deref()
                    });
                    self.merge_session_metadata(vec![session]);
                    if selection_untouched {
                        self.focus_session(&session_id);
                    }
                }
                Ok(None) => {
                    let expired = self
                        .pending_external_sessions
                        .get(&session_id)
                        .is_some_and(|pending| pending.deadline <= now);
                    if expired {
                        self.pending_external_sessions.remove(&session_id);
                    } else if let Some(pending) =
                        self.pending_external_sessions.get_mut(&session_id)
                    {
                        pending.next_attempt = now + Duration::from_millis(500);
                    }
                }
                Err(error) => {
                    self.pending_external_sessions.remove(&session_id);
                    self.status_message = Some(format!(
                        "Cannot load new tmux session {session_id}: {error}"
                    ));
                }
            }
        }
    }

    pub fn begin_session_load(
        &mut self,
        receiver: mpsc::Receiver<crate::session::loader::SessionLoadResult>,
    ) {
        self.session_load_receiver = Some(receiver);
        self.session_load_kind = SessionLoad::Startup;
    }

    /// Whether a scan the user is waiting on is in flight: the one at startup, or a
    /// refresh they asked for. A timed rescan is deliberately not, so it neither puts a
    /// spinner in the list's title every two minutes nor speeds up the redraw cadence.
    pub fn sessions_loading(&self) -> bool {
        self.session_load_receiver.is_some()
            && self.session_load_kind != SessionLoad::Refresh { requested: false }
    }

    pub fn session_refresh_requested(&self) -> bool {
        self.session_load_receiver.is_some()
            && self.session_load_kind == SessionLoad::Refresh { requested: true }
    }

    /// Record that CST itself just changed a session's metadata, so a rescan already
    /// in flight does not put back what it read before the change.
    pub fn note_session_changed(&mut self, session_id: &str) {
        if self.session_load_receiver.is_some() {
            self.sessions_changed_during_scan
                .insert(session_id.to_string());
        }
    }

    /// `F5`: rescan Copilot's history for sessions started, renamed or deleted outside
    /// this CST.
    pub fn request_session_refresh(&mut self) {
        match self.session_load_kind {
            _ if self.session_load_receiver.is_none() => {
                self.start_session_refresh(true);
            }
            SessionLoad::Startup => {
                self.status_message = Some("Sessions are still loading".to_string());
            }
            // A timed rescan is already under way; it only has to start reporting.
            SessionLoad::Refresh { .. } => {
                self.session_load_kind = SessionLoad::Refresh { requested: true };
            }
        }
    }

    /// The timed rescan, run from the main loop. It only runs while the list is on
    /// screen and idle: nobody is looking at it otherwise, and rows moving under a
    /// search or a rename would be more surprising than a list a little out of date.
    pub fn poll_session_refresh(&mut self) {
        if self.session_load_receiver.is_some()
            || self.view != View::List
            || self.mode != Mode::Normal
            || self.grabbed_favorite.is_some()
        {
            return;
        }
        let since = self.last_session_scan.elapsed();
        if since >= SESSION_REFRESH_INTERVAL
            || (self.session_refresh_on_return && since >= SESSION_REFRESH_MIN_GAP)
        {
            self.start_session_refresh(false);
        }
    }

    fn start_session_refresh(&mut self, requested: bool) {
        let receiver = crate::session::loader::load_sessions_async(self.copilot_home.clone());
        self.begin_session_refresh(receiver, requested);
    }

    pub(crate) fn begin_session_refresh(
        &mut self,
        receiver: mpsc::Receiver<crate::session::loader::SessionLoadResult>,
        requested: bool,
    ) {
        self.sessions_changed_during_scan.clear();
        self.session_refresh_on_return = false;
        self.session_load_receiver = Some(receiver);
        self.session_load_kind = SessionLoad::Refresh { requested };
    }

    pub fn background_work_pending(&self) -> bool {
        self.session_load_receiver.is_some()
            || self.update_receiver.is_some()
            || self.update_install_receiver.is_some()
            || self.update_restart_ready()
            || self.notification_pending > 0
            || self
                .background_popup
                .as_ref()
                .is_some_and(crate::background::Popup::is_loading)
            || self.telegram_pending > 0
            || self
                .telegram_wizard
                .as_ref()
                .is_some_and(crate::telegram::wizard::Wizard::is_busy)
            || self.github_request_receiver.is_some()
            || self.github_patch_receiver.is_some()
            || self.github_review_receiver.is_some()
            || self.github_repo_receiver.is_some()
            || self.github_reference_receiver.is_some()
            || self
                .scratchpad
                .as_ref()
                .is_some_and(Scratchpad::autosave_pending)
    }

    pub fn detail_load_pending(&self) -> bool {
        self.detail_pending.is_some()
    }

    pub fn begin_notification_cycle(&mut self, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        let length = std::fs::metadata(self.notification_events_path(session_id))
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        self.notification_cycle_offsets
            .insert(session_id.to_string(), length);
    }

    #[cfg(test)]
    pub fn notification_cycle_offset(&self, session_id: &str) -> Option<u64> {
        self.notification_cycle_offsets.get(session_id).copied()
    }

    fn notification_events_path(&self, session_id: &str) -> PathBuf {
        self.copilot_home
            .join("session-state")
            .join(session_id)
            .join("events.jsonl")
    }

    pub fn enqueue_notification(
        &mut self,
        kind: NotificationKind,
        session_title: String,
        session_id: Option<&str>,
    ) {
        self.enqueue_notification_to(kind, session_title, session_id, true);
    }

    /// The answer to something asked from the phone: Telegram only, ntfy kept quiet.
    pub fn enqueue_phone_report(
        &mut self,
        kind: NotificationKind,
        session_title: String,
        session_id: Option<&str>,
    ) {
        self.enqueue_notification_to(kind, session_title, session_id, false);
    }

    fn enqueue_notification_to(
        &mut self,
        kind: NotificationKind,
        session_title: String,
        session_id: Option<&str>,
        ntfy_too: bool,
    ) {
        if self.notification_drain_started.is_some() {
            return;
        }
        // Notification routing and credentials are side-effect-critical. While
        // Settings is open, read a separate disk snapshot so unsaved UI edits remain
        // untouched but another instance can still revoke or redirect delivery.
        let effective = if self.mode == Mode::Settings {
            match config::load_existing_base_config(&self.global_config_path) {
                Ok(Some(config)) => config,
                Ok(None) => return,
                Err(error) => {
                    self.status_message = Some(format!(
                        "Notification skipped: cannot read global settings: {error}"
                    ));
                    return;
                }
            }
        } else {
            self.request_config_reload();
            self.config.clone()
        };
        // Two channels, each gated on its own settings: ntfy being off or misconfigured
        // must not silence Telegram, or the other way round.
        if ntfy_too {
            self.enqueue_ntfy(&effective, kind, &session_title, session_id);
        }
        self.enqueue_telegram(&effective, kind, &session_title, session_id);
    }

    /// Where a session's event log is, with the bounds of its current work cycle.
    fn cycle_window(
        &self,
        session_id: Option<&str>,
    ) -> (Option<PathBuf>, Option<u64>, Option<u64>) {
        let events_path = session_id
            .filter(|session_id| !session_id.is_empty())
            .map(|session_id| self.notification_events_path(session_id));
        let events_start = session_id
            .and_then(|session_id| self.notification_cycle_offsets.get(session_id))
            .copied();
        let events_end = events_path
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map(|metadata| metadata.len());
        (events_path, events_start, events_end)
    }

    fn enqueue_ntfy(
        &mut self,
        effective: &UserConfig,
        kind: NotificationKind,
        session_title: &str,
        session_id: Option<&str>,
    ) {
        let configured = &effective.notifications;
        let event_enabled = match kind {
            NotificationKind::Ready
            | NotificationKind::Question
            | NotificationKind::PlanApproval
            | NotificationKind::BackgroundDone => configured.ready,
            NotificationKind::Error => configured.error,
        };
        if !configured.enabled || !event_enabled {
            return;
        }
        if let Err(error) = config::validate_user_notification_config(effective) {
            self.status_message = Some(format!("Notifications disabled: {error}"));
            return;
        }
        // A process ending is not a turn ending: the session said nothing new, and
        // its last message has been sent already.
        let (events_path, events_start, events_end) =
            if effective.ntfy_verbose && kind != NotificationKind::BackgroundDone {
                self.cycle_window(session_id)
            } else {
                (None, None, None)
            };
        let request = NotificationRequest {
            config: configured.clone(),
            access_token: effective.ntfy_access_token.clone(),
            verbose: effective.ntfy_verbose,
            session_title: session_title.to_string(),
            kind,
            events_path,
            events_start,
            events_end,
        };
        #[cfg(test)]
        {
            self.notification_requests.push(request);
        }
        #[cfg(not(test))]
        {
            let worker = self
                .notification_worker
                .get_or_insert_with(NotificationWorker::start);
            match worker.enqueue(request) {
                Ok(()) => self.notification_pending += 1,
                Err(error) => {
                    self.status_message = Some(format!("Notification failed: {error}"));
                }
            }
        }
    }

    /// The Telegram half of a notification: what the session said, to the paired chat.
    fn enqueue_telegram(
        &mut self,
        effective: &UserConfig,
        kind: NotificationKind,
        session_title: &str,
        session_id: Option<&str>,
    ) {
        use crate::config::TelegramContent;
        use crate::telegram::worker::{Outbound, OutboundJob};

        let configured = &effective.telegram;
        if !configured.enabled {
            return;
        }
        let (Some(chat_id), Some(_)) = (configured.chat_id, configured.user_id) else {
            // Enabled but never paired: the settings row says to run Set up. Nothing to
            // send anything to.
            return;
        };
        if let Err(error) = config::validate_telegram_config(effective) {
            self.status_message = Some(format!("Telegram disabled: {error}"));
            return;
        }
        let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
            return;
        };
        // The name the session list shows, when the session is known; the pane title
        // is what the terminal set, which before Copilot names the window is the
        // executable's path.
        let title = self
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(|session| session.display_name().to_string())
            .unwrap_or_else(|| session_title.to_string());
        let content = match configured.content {
            TelegramContent::Status => crate::telegram::Content {
                kind,
                title,
                body: None,
                question: None,
                plan_summary: None,
                repository: None,
            },
            TelegramContent::Full => {
                let (events_path, events_start, events_end) = self.cycle_window(Some(session_id));
                let mut content = crate::notifications::telegram_content(
                    kind,
                    &title,
                    events_path.as_deref(),
                    events_start,
                    events_end,
                );
                content.repository = self.repository_for_session(session_id);
                content
            }
        };
        let outbound = Outbound {
            token: effective.telegram_bot_token.trim().to_string(),
            api_base: configured.api_base.clone(),
            chat_id,
            mode: configured.chat_mode,
            job: OutboundJob::Notify {
                session_id: session_id.to_string(),
                content,
            },
        };
        self.send_telegram(outbound);
    }

    /// Hand one job to the sending thread, starting it on first use.
    pub(crate) fn send_telegram(&mut self, outbound: crate::telegram::worker::Outbound) {
        #[cfg(test)]
        {
            self.telegram_outbound.push(outbound);
        }
        #[cfg(not(test))]
        {
            let root = self.telegram_state_root.clone();
            let worker = self
                .telegram_worker
                .get_or_insert_with(|| crate::telegram::worker::TelegramWorker::start(root, None));
            match worker.enqueue(outbound) {
                Ok(()) => self.telegram_pending += 1,
                Err(error) => {
                    self.status_message = Some(format!("Telegram failed: {error}"));
                }
            }
        }
    }

    pub fn poll_telegram_results(&mut self) {
        let Some(worker) = self.telegram_worker.as_ref() else {
            return;
        };
        while let Some(result) = worker.try_result() {
            self.telegram_pending = self.telegram_pending.saturating_sub(1);
            if let Err(error) = result.result {
                self.status_message = Some(format!("Telegram failed: {error}"));
            }
        }
    }

    /// What the poll loop needs from the settings, or `None` when it should not run.
    pub fn telegram_poll_settings(&self) -> Option<crate::telegram::worker::PollSettings> {
        let configured = &self.config.telegram;
        // Pairing needs the poll loop before the channel is on: the code is seen by
        // polling. So a wizard waiting for its code counts as a reason to poll.
        let pairing = self
            .telegram_wizard
            .as_ref()
            .is_some_and(|wizard| wizard.pairing.is_some());
        if !(configured.enabled || pairing)
            || config::validate_telegram_bot_token(&self.config.telegram_bot_token).is_err()
            || config::normalize_telegram_api_base(&configured.api_base).is_err()
        {
            return None;
        }
        let paired = match (configured.chat_id, configured.user_id) {
            (Some(chat_id), Some(user_id)) => Some(crate::telegram::Paired {
                chat_id,
                user_id,
                mode: configured.chat_mode,
            }),
            _ => None,
        };
        Some(crate::telegram::worker::PollSettings {
            token: self.config.telegram_bot_token.trim().to_string(),
            api_base: configured.api_base.clone(),
            paired,
            replies: configured.replies,
            content_full: configured.content == crate::config::TelegramContent::Full,
            copilot_home: self.copilot_home.clone(),
        })
    }

    /// Act on anything the Telegram state file says, now that pane state is knowable.
    ///
    /// Cheap on the idle tick: one `stat` unless the file changed. The file is how a CST
    /// that is not polling learns what arrived, so this runs whether or not this
    /// process's own poller announced anything.
    pub fn flush_telegram_replies(&mut self) -> bool {
        let modified = crate::telegram::store::modified_in(&self.telegram_state_root);
        let discovered = modified != self.telegram_state_seen;
        if discovered {
            self.telegram_state_seen = modified;
            let state = crate::telegram::store::load_in(&self.telegram_state_root);
            self.telegram_live_replies = state.replies.len();
            self.telegram_live_views = state.follows.len() + state.peeks.len();
            self.telegram_closing
                .retain(|session_id| state.follow_mut_ref(session_id).is_some());
        }
        let mut changed = discovered && self.telegram_pairing_arrived();
        if self.telegram_live_replies > 0 {
            changed |= self.deliver_telegram_replies();
        }
        if self.telegram_live_views > 0 {
            changed |= self.serve_telegram_views();
        }
        changed
    }

    /// How long a `/peek` waits for the CST that has the session in a tab before the
    /// phone is told nobody has it open.
    const VIEW_PATIENCE_SECS: i64 = 60;

    /// Answer the phone's `/peek`s and keep its `/follow`s current, for the panes this
    /// CST hosts.
    ///
    /// A screen is readable only by the process that owns the pane, so this runs here
    /// rather than in the poller. Each pass stamps the follows it shows as hosted, which
    /// keeps the poller's log view off them; a stamp that goes stale, because this CST
    /// closed, hands them back.
    fn serve_telegram_views(&mut self) -> bool {
        use crate::config::TelegramChatMode;
        use crate::telegram::follow::{self, EndReason, ScreenView};
        use crate::telegram::wording;
        use crate::telegram::worker::OutboundJob;

        let state = crate::telegram::store::load_in(&self.telegram_state_root);
        if state.peeks.is_empty() && state.follows.is_empty() {
            self.telegram_live_views = 0;
            return false;
        }
        let forum = self.config.telegram.chat_mode == TelegramChatMode::Forum;
        let now = chrono::Utc::now();
        let mut changed = false;
        let mut hosted = None;

        for peek in &state.peeks {
            let title = self.telegram_session_title(&peek.session_id);
            match self.pane_screen_rows(&peek.session_id) {
                Some(rows) => {
                    let shown_title = (!forum).then_some(title.as_str());
                    let picture = peek
                        .image
                        .then(|| self.pane_screen_picture(&peek.session_id))
                        .flatten();
                    match picture {
                        Some(Ok(png)) => {
                            self.send_telegram_job(OutboundJob::Photo {
                                session_id: peek.session_id.clone(),
                                thread_id: peek.thread_id,
                                reply_to: Some(peek.user_message_id),
                                png,
                                caption_html: follow::peek_caption(shown_title),
                                fallback_html: follow::render_peek(shown_title, &rows),
                            });
                        }
                        picture => {
                            let mut html = follow::render_peek(shown_title, &rows);
                            if let Some(Err(reason)) = picture {
                                html = format!(
                                    "<i>{}</i>\n{html}",
                                    crate::telegram::escape_html(&follow::wording::image_failed(
                                        &reason
                                    ))
                                );
                            }
                            self.send_telegram_job(OutboundJob::Html {
                                session_id: peek.session_id.clone(),
                                thread_id: peek.thread_id,
                                reply_to: Some(peek.user_message_id),
                                html,
                            });
                        }
                    }
                }
                None => {
                    // Another CST with the session in a tab answers it; one in no tab
                    // anywhere gets the same answer a reply would.
                    let elsewhere = hosted
                        .get_or_insert_with(|| self.sessions_hosted_elsewhere())
                        .contains(&peek.session_id);
                    let age = (now - peek.requested_at).num_seconds();
                    if elsewhere && age < Self::VIEW_PATIENCE_SECS {
                        continue;
                    }
                    self.telegram_say(
                        &peek.session_id,
                        Some(peek.user_message_id),
                        wording::not_open(&title),
                    );
                }
            }
            self.update_telegram(|state| state.drop_peek(peek.user_message_id));
            changed = true;
        }

        for current in &state.follows {
            let Some(pane_id) = self.pane_for_session(&current.session_id) else {
                continue;
            };
            if self.telegram_closing.contains(&current.session_id) {
                continue;
            }
            let Some((rows, working, running)) = self
                .mux
                .as_ref()
                .and_then(|mux| mux.pane(pane_id))
                .map(|pane| {
                    (
                        pane.with_screen(crate::telegram::screen::rows)
                            .unwrap_or_default(),
                        pane.is_working(),
                        pane.is_running(),
                    )
                })
            else {
                continue;
            };
            let title = (!forum).then(|| self.telegram_session_title(&current.session_id));
            let ends_in = (current.expires_at - now)
                .to_std()
                .unwrap_or(std::time::Duration::ZERO);
            let view = ScreenView {
                title: title.as_deref(),
                turn_running: working,
                ends_in,
                rows: &rows,
            };
            let ending = if current.stop_requested {
                Some(EndReason::Stopped)
            } else if !running {
                Some(EndReason::SessionClosed)
            } else if now >= current.expires_at {
                Some(EndReason::Expired)
            } else {
                None
            };
            if let Some(reason) = ending {
                let html = follow::render_screen_ended(&view, reason);
                self.send_telegram_job(OutboundJob::FollowClose {
                    session_id: current.session_id.clone(),
                    thread_id: current.thread_id,
                    reply_to: current.user_message_id,
                    html,
                });
                self.telegram_closing.insert(current.session_id.clone());
                changed = true;
                continue;
            }

            let stale_stamp = current
                .hosted_at
                .is_none_or(|at| (now - at) >= chrono::Duration::seconds(10));
            let recently_shown = current
                .last_edit_at
                .is_some_and(|at| (now - at).to_std().unwrap_or_default() < follow::EDIT_EVERY);
            if recently_shown {
                if stale_stamp {
                    self.update_telegram(|state| {
                        if let Some(live) = state.follow_mut(&current.session_id) {
                            live.hosted_at = Some(now);
                        }
                    });
                }
                continue;
            }
            let html = follow::render_screen(&view);
            let hash = follow::content_hash(&html);
            if current.message_id.is_some() && current.last_hash == Some(hash) {
                if stale_stamp {
                    self.update_telegram(|state| {
                        if let Some(live) = state.follow_mut(&current.session_id) {
                            live.hosted_at = Some(now);
                        }
                    });
                }
                continue;
            }
            // Claimed before sending, so the next pass sees a fresh edit and waits for
            // the sender to record the message id rather than sending a second copy.
            self.update_telegram(|state| {
                if let Some(live) = state.follow_mut(&current.session_id) {
                    live.last_edit_at = Some(now);
                    live.last_hash = Some(hash);
                    live.hosted_at = Some(now);
                }
            });
            self.send_telegram_job(OutboundJob::FollowShow {
                session_id: current.session_id.clone(),
                thread_id: current.thread_id,
                reply_to: current.user_message_id,
                html,
            });
            changed = true;
        }
        changed
    }

    /// The rows of a session's screen, when this CST has its pane.
    fn pane_screen_rows(&self, session_id: &str) -> Option<Vec<String>> {
        let pane_id = self.pane_for_session(session_id)?;
        let pane = self.mux.as_ref()?.pane(pane_id)?;
        if !pane.is_running() {
            return None;
        }
        pane.with_screen(crate::telegram::screen::rows)
    }

    /// A session's screen drawn as a PNG, when this CST has its pane. Drawing a
    /// hundred by thirty cells takes a few milliseconds; the parser lock is held only
    /// for the copy of the cells.
    fn pane_screen_picture(&self, session_id: &str) -> Option<Result<Vec<u8>, String>> {
        use crate::telegram::image;
        let pane_id = self.pane_for_session(session_id)?;
        let pane = self.mux.as_ref()?.pane(pane_id)?;
        if !pane.is_running() {
            return None;
        }
        let cells = pane.with_screen(image::cells)?;
        Some(image::render(&cells, image::DARK_BG))
    }

    /// Hand a job to the sender with the credentials in force now.
    fn send_telegram_job(&mut self, job: crate::telegram::worker::OutboundJob) {
        let telegram = &self.config.telegram;
        let Some(chat_id) = telegram.chat_id else {
            return;
        };
        let outbound = crate::telegram::worker::Outbound {
            token: self.config.telegram_bot_token.trim().to_string(),
            api_base: telegram.api_base.clone(),
            chat_id,
            mode: telegram.chat_mode,
            job,
        };
        self.send_telegram(outbound);
    }

    /// What is said to the phone about a session: its name as the list shows it.
    fn telegram_session_title(&self, session_id: &str) -> String {
        self.sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(|session| session.display_name().to_string())
            .or_else(|| {
                self.mux.as_ref().and_then(|mux| {
                    mux.pane_for_session(session_id)
                        .and_then(|id| mux.pane(id))
                        .map(|pane| pane.title.clone())
                })
            })
            .unwrap_or_else(|| format!("session {}", session_id.get(..8).unwrap_or(session_id)))
    }

    /// Send words back to the paired chat about a session, as a reply to the user's
    /// message when there is one.
    fn telegram_say(&mut self, session_id: &str, reply_to: Option<i64>, text: String) {
        let telegram = &self.config.telegram;
        let Some(chat_id) = telegram.chat_id else {
            return;
        };
        let thread_id = crate::telegram::store::load_in(&self.telegram_state_root)
            .topics
            .get(session_id)
            .map(|topic| topic.thread_id);
        let outbound = crate::telegram::worker::Outbound {
            token: self.config.telegram_bot_token.trim().to_string(),
            api_base: telegram.api_base.clone(),
            chat_id,
            mode: telegram.chat_mode,
            job: crate::telegram::worker::OutboundJob::Say {
                session_id: Some(session_id.to_string()),
                thread_id,
                reply_to,
                text,
            },
        };
        self.send_telegram(outbound);
    }

    /// How long an answer may stay pending in the form after its last key before the
    /// phone is told it did not take. The form redraws within a second; this is slack
    /// for a loaded machine, not a wait for anything.
    const ANSWER_PATIENCE_SECS: i64 = 20;

    pub fn telegram_keys_pending(&self) -> bool {
        !self.telegram_keys.is_empty()
    }

    /// Play the next key of a phone answer into its form.
    ///
    /// One key per pass, with a short gap, and a longer one where the form moves to
    /// its next field: the keys after the first field are played blind, so the form
    /// must have redrawn before the next lands. The pump loop runs at its fast
    /// cadence while keys are waiting, so this never needs to sleep.
    pub fn pump_telegram_keys(&mut self) {
        use crate::telegram::answer::Key;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let now = std::time::Instant::now();
        if self.telegram_key_due.is_some_and(|due| now < due) {
            return;
        }
        let Some((pane_id, key)) = self.telegram_keys.pop_front() else {
            return;
        };
        let Some(pane) = self.mux.as_mut().and_then(|mux| mux.pane_mut(pane_id)) else {
            self.telegram_keys.retain(|(id, _)| *id != pane_id);
            return;
        };
        let gap = match key {
            Key::Settle => std::time::Duration::from_millis(400),
            _ => std::time::Duration::from_millis(60),
        };
        let press = |pane: &mut crate::mux::Pane, code: KeyCode, modifiers: KeyModifiers| {
            pane.send_key(&KeyEvent::new(code, modifiers))
        };
        let result = match key {
            Key::Down => press(pane, KeyCode::Down, KeyModifiers::NONE),
            Key::Enter => press(pane, KeyCode::Enter, KeyModifiers::NONE),
            Key::ClearLine => press(pane, KeyCode::Char('u'), KeyModifiers::CONTROL),
            Key::Text(text) => pane.send_text(&text),
            Key::Settle => Ok(()),
        };
        if result.is_err() {
            // The pane is gone or refused the write; the rest of the answer cannot
            // land, and the reply ages out into "did not take".
            self.telegram_keys.retain(|(id, _)| *id != pane_id);
        }
        self.telegram_key_due = Some(now + gap);
    }

    /// Tell the phone a reply is waiting for the turn to end, with a Cancel under it.
    fn telegram_queued_notice(
        &mut self,
        session_id: &str,
        reply: &crate::telegram::store::Reply,
        title: &str,
    ) {
        use crate::telegram::queue::{cancel_button, CancelSource};
        use crate::telegram::wording;

        let telegram = &self.config.telegram;
        let Some(chat_id) = telegram.chat_id else {
            return;
        };
        let thread_id = crate::telegram::store::load_in(&self.telegram_state_root)
            .topics
            .get(session_id)
            .map(|topic| topic.thread_id);
        let outbound = crate::telegram::worker::Outbound {
            token: self.config.telegram_bot_token.trim().to_string(),
            api_base: telegram.api_base.clone(),
            chat_id,
            mode: telegram.chat_mode,
            job: crate::telegram::worker::OutboundJob::Notice {
                session_id: Some(session_id.to_string()),
                thread_id,
                reply_to: Some(reply.user_message_id),
                text: wording::queued(title),
                buttons: vec![cancel_button(reply.update_id, CancelSource::Notice)],
                queued_for: Some(reply.update_id),
            },
        };
        self.send_telegram(outbound);
    }

    fn telegram_edit(&mut self, message_id: i64, text: String) {
        let telegram = &self.config.telegram;
        let Some(chat_id) = telegram.chat_id else {
            return;
        };
        let outbound = crate::telegram::worker::Outbound {
            token: self.config.telegram_bot_token.trim().to_string(),
            api_base: telegram.api_base.clone(),
            chat_id,
            mode: telegram.chat_mode,
            job: crate::telegram::worker::OutboundJob::Edit {
                message_id,
                html: crate::telegram::escape_html(&text),
            },
        };
        self.send_telegram(outbound);
    }

    fn telegram_react(&mut self, message_id: i64) {
        let telegram = &self.config.telegram;
        let Some(chat_id) = telegram.chat_id else {
            return;
        };
        let outbound = crate::telegram::worker::Outbound {
            token: self.config.telegram_bot_token.trim().to_string(),
            api_base: telegram.api_base.clone(),
            chat_id,
            mode: telegram.chat_mode,
            job: crate::telegram::worker::OutboundJob::React { message_id },
        };
        self.send_telegram(outbound);
    }

    fn update_telegram(&self, change: impl FnOnce(&mut crate::telegram::store::TelegramState)) {
        let _ = crate::telegram::store::update_in(&self.telegram_state_root, change);
    }

    /// Whether CST itself has text sitting in this session's composer.
    ///
    /// `note_injection` keeps `has_draft()` true until a turn starts, so without this a
    /// reply arriving just after a thread wake-up would be refused as "the user's
    /// draft", which it is not.
    fn injection_outstanding(&self, session_id: &str) -> bool {
        crate::threads::store::load_in(&self.thread_state_root)
            .notices
            .iter()
            .any(|notice| {
                notice.session_id == session_id
                    && notice.status == crate::threads::NoticeStatus::Sent
            })
            || crate::telegram::store::load_in(&self.telegram_state_root)
                .replies
                .iter()
                .any(|reply| {
                    reply.session_id == session_id
                        && reply.status == crate::telegram::store::ReplyStatus::Sent
                })
    }

    /// Deliver what the phone sent, refuse what cannot be delivered, and say which.
    ///
    /// Shaped like `flush_thread_wakes`, with one deliberate difference: nothing is held
    /// for the user. A reply is an answer to something they just read on the phone, so
    /// when it cannot land they are told there and then, and the message stays in
    /// Telegram to send again.
    fn deliver_telegram_replies(&mut self) -> bool {
        use crate::telegram::store::ReplyStatus;
        use crate::telegram::wording;

        let replies = crate::telegram::store::load_in(&self.telegram_state_root).replies;
        if replies.is_empty() {
            self.telegram_live_replies = 0;
            return false;
        }
        let mut changed = false;
        let mut hosted = None;
        for reply in replies {
            let session_id = reply.session_id.clone();
            let title = self.telegram_session_title(&session_id);
            if reply.status == ReplyStatus::Sent && !reply.answering {
                // In a composer. Held until it empties, which is the evidence a turn took
                // it; a second reply typed on top would arrive as one garbled message.
                if self.pane_for_session(&session_id).is_some()
                    && self.composer_is_free(&session_id)
                {
                    self.update_telegram(|state| state.drop_reply(reply.update_id));
                    changed = true;
                }
                continue;
            }
            if reply.status == ReplyStatus::Sent && reply.answering {
                // Keyed into the form. The question leaving the pane's pending inputs
                // is the evidence it took; what Copilot recorded is what the phone is
                // told, because the keys after the first field were played blind.
                let Some(pane_id) = self.pane_for_session(&session_id) else {
                    continue;
                };
                let Some(tool_call_id) = reply.tool_call_id.clone() else {
                    self.update_telegram(|state| state.drop_reply(reply.update_id));
                    changed = true;
                    continue;
                };
                let still_pending = self
                    .mux
                    .as_ref()
                    .and_then(|mux| mux.pane(pane_id))
                    .is_some_and(|pane| pane.pending_inputs().any(|(id, _)| id == tool_call_id));
                let keys_outstanding = self.telegram_keys.iter().any(|(id, _)| *id == pane_id);
                if !still_pending {
                    let (events_path, start, end) = self.cycle_window(Some(&session_id));
                    let recorded = match (events_path, start, end) {
                        (Some(path), Some(start), Some(end)) => {
                            crate::notifications::recorded_answer(&path, start, end, &tool_call_id)
                        }
                        _ => None,
                    }
                    .unwrap_or_else(|| "(not recorded)".to_string());
                    self.telegram_say(
                        &session_id,
                        Some(reply.user_message_id),
                        wording::answered(&title, &recorded),
                    );
                    self.telegram_react(reply.user_message_id);
                    self.update_telegram(|state| state.drop_reply(reply.update_id));
                    changed = true;
                } else if !keys_outstanding && reply.age_seconds() >= Self::ANSWER_PATIENCE_SECS {
                    self.telegram_say(
                        &session_id,
                        Some(reply.user_message_id),
                        wording::answer_not_taken(&title),
                    );
                    self.update_telegram(|state| state.drop_reply(reply.update_id));
                    changed = true;
                }
                continue;
            }

            let session_exists = self.sessions.iter().any(|session| session.id == session_id)
                || self.pane_for_session(&session_id).is_some();
            if !session_exists {
                self.telegram_say(&session_id, Some(reply.user_message_id), wording::deleted());
                let topic = crate::telegram::store::load_in(&self.telegram_state_root)
                    .topics
                    .contains_key(&session_id);
                if topic {
                    if let Some(chat_id) = self.config.telegram.chat_id {
                        let outbound = crate::telegram::worker::Outbound {
                            token: self.config.telegram_bot_token.trim().to_string(),
                            api_base: self.config.telegram.api_base.clone(),
                            chat_id,
                            mode: self.config.telegram.chat_mode,
                            job: crate::telegram::worker::OutboundJob::CloseTopic {
                                session_id: session_id.clone(),
                            },
                        };
                        self.send_telegram(outbound);
                    }
                }
                self.update_telegram(|state| state.drop_reply(reply.update_id));
                changed = true;
                continue;
            }

            if !self.has_running_pane_for(&session_id) {
                // Another CST with the session in a tab delivers it. Only a tab counts:
                // a session running in a bare terminal has nobody to type into it, and
                // the phone should not wait five minutes to hear that.
                let in_another_tab = hosted
                    .get_or_insert_with(|| self.sessions_hosted_elsewhere())
                    .contains(&session_id);
                if in_another_tab && reply.age_seconds() < Self::WAKE_PATIENCE_SECS {
                    continue;
                }
                self.telegram_say(
                    &session_id,
                    Some(reply.user_message_id),
                    wording::not_open(&title),
                );
                self.update_telegram(|state| state.drop_reply(reply.update_id));
                changed = true;
                continue;
            }

            if reply.presses_escape {
                // Wanted exactly when the session is stuck in a menu, so none of the
                // checks below apply: Escape closes what a turn, a question or a draft
                // would otherwise block.
                let pressed = self
                    .pane_for_session(&session_id)
                    .and_then(|id| self.mux.as_mut()?.pane_mut(id))
                    .map(|pane| {
                        pane.send_key(&crossterm::event::KeyEvent::new(
                            crossterm::event::KeyCode::Esc,
                            crossterm::event::KeyModifiers::NONE,
                        ))
                    });
                match pressed {
                    Some(Ok(())) => self.telegram_react(reply.user_message_id),
                    _ => self.telegram_say(
                        &session_id,
                        Some(reply.user_message_id),
                        wording::not_open(&title),
                    ),
                }
                self.update_telegram(|state| state.drop_reply(reply.update_id));
                changed = true;
                continue;
            }

            let pane_state = self.mux.as_ref().and_then(|mux| {
                mux.pane_for_session(&session_id)
                    .and_then(|id| mux.pane(id))
                    .map(|pane| {
                        (
                            pane.is_working(),
                            pane.awaiting_tool_permission(),
                            pane.requires_user_action(),
                            pane.has_draft(),
                            pane.has_user_draft(),
                        )
                    })
            });
            let Some((working, permission_wait, user_action, draft, user_draft)) = pane_state
            else {
                continue;
            };

            // A question, a plan approval or a permission prompt all happen in the
            // middle of a turn, so the pane counts as working then too. They come
            // first: "queued until this turn ends" would be a promise about a turn
            // that cannot end until somebody answers. Seen live, with a reply left
            // waiting behind an open question.
            //
            // A reply during a plain turn is not held: it goes in now and steers the
            // turn, as typing at the keyboard would. Only `/queue <text>` waits, and so
            // does anything arriving behind text CST itself put in the composer.
            let blocked_on_user = permission_wait || user_action;
            // Text of CST's own: a phone reply or a wake-up pressed in and not yet taken
            // by a turn. The pane knows about both; the thread store only about the
            // second, and is kept for the record it carries across restarts.
            let behind_cst = draft && (!user_draft || self.injection_outstanding(&session_id));
            if working && !blocked_on_user && (reply.holds_for_idle || behind_cst) {
                if !reply.queued_told {
                    self.telegram_queued_notice(&session_id, &reply, &title);
                    self.update_telegram(|state| {
                        if let Some(held) = state.reply_mut(reply.update_id) {
                            held.queued_told = true;
                        }
                    });
                    changed = true;
                }
                if reply.age_seconds() >= Self::WORKING_CLOCK_SLACK_SECS {
                    self.update_telegram(|state| {
                        if let Some(held) = state.reply_mut(reply.update_id) {
                            held.planned_at = chrono::Utc::now();
                        }
                    });
                }
                continue;
            }

            if permission_wait {
                self.telegram_say(
                    &session_id,
                    Some(reply.user_message_id),
                    wording::permission_wait(&title),
                );
                self.update_telegram(|state| state.drop_reply(reply.update_id));
                changed = true;
                continue;
            }
            if user_action {
                // A question or a plan approval is open. A question is answered by
                // playing the reply into Copilot's form as keys, whatever the reply
                // was written against: the phone was shown this question, and a
                // reply written for an earlier one that has since been answered at
                // the PC is an ordinary message and goes in as one. A plan approval
                // is still done at the PC.
                let pane_id = self.pane_for_session(&session_id);
                let open: Vec<(String, crate::events::lifecycle::InputKind)> = self
                    .mux
                    .as_ref()
                    .and_then(|mux| pane_id.and_then(|id| mux.pane(id)))
                    .map(|pane| {
                        pane.pending_inputs()
                            .map(|(id, kind)| (id.to_string(), kind))
                            .collect()
                    })
                    .unwrap_or_default();
                let plan = open
                    .iter()
                    .any(|(_, kind)| *kind == crate::events::lifecycle::InputKind::PlanApproval);
                let pending_question = open
                    .iter()
                    .find(|(_, kind)| *kind == crate::events::lifecycle::InputKind::Question)
                    .map(|(id, _)| id.clone());
                if plan {
                    self.telegram_say(
                        &session_id,
                        Some(reply.user_message_id),
                        wording::plan_not_supported(&title),
                    );
                    self.update_telegram(|state| state.drop_reply(reply.update_id));
                    changed = true;
                    continue;
                }
                let (events_path, start, end) = self.cycle_window(Some(&session_id));
                let question = match (events_path, start, end) {
                    (Some(path), Some(start), Some(end)) => {
                        crate::notifications::pending_question(&path, start, end)
                    }
                    _ => None,
                };
                match (question, pending_question, pane_id) {
                    (Some(question), Some(tool_call_id), Some(pane_id))
                        if question.tool_call_id == tool_call_id =>
                    {
                        let (keys, _) = crate::telegram::answer::plan(&question, &reply.text);
                        self.telegram_keys
                            .extend(keys.into_iter().map(|key| (pane_id, key)));
                        if let Some(pane) = self.mux.as_mut().and_then(|mux| mux.pane_mut(pane_id))
                        {
                            pane.note_phone_turn();
                        }
                        self.update_telegram(|state| {
                            if let Some(held) = state.reply_mut(reply.update_id) {
                                held.status = ReplyStatus::Sent;
                                held.answering = true;
                                held.tool_call_id = Some(tool_call_id);
                                held.planned_at = chrono::Utc::now();
                            }
                        });
                        self.status_message =
                            Some(format!("Telegram answered a question in {title}"));
                    }
                    _ => {
                        self.telegram_say(
                            &session_id,
                            Some(reply.user_message_id),
                            wording::question_not_supported(&title),
                        );
                        self.update_telegram(|state| state.drop_reply(reply.update_id));
                    }
                }
                changed = true;
                continue;
            }

            if draft {
                if !user_draft || self.injection_outstanding(&session_id) {
                    // CST's own text, not the user's. Queue behind it, as thread
                    // notices queue behind each other.
                    if !reply.queued_told {
                        self.telegram_queued_notice(&session_id, &reply, &title);
                        self.update_telegram(|state| {
                            if let Some(held) = state.reply_mut(reply.update_id) {
                                held.queued_told = true;
                            }
                        });
                        changed = true;
                    }
                    continue;
                }
                self.telegram_say(
                    &session_id,
                    Some(reply.user_message_id),
                    wording::has_draft(&title),
                );
                self.update_telegram(|state| state.drop_reply(reply.update_id));
                changed = true;
                continue;
            }

            let ready = if working {
                self.session_ready_for_steer(&session_id)
            } else {
                self.session_ready_for_wake(&session_id)
            };
            if ready && self.paste_ready(&session_id, &reply.text) {
                self.deliver_telegram_text(&reply, &title, working);
                changed = true;
            } else if reply.age_seconds() >= Self::WAKE_PATIENCE_SECS {
                // Blank for five minutes, or never came to accept a paste: say so
                // rather than keep the user waiting in silence.
                self.telegram_say(
                    &session_id,
                    Some(reply.user_message_id),
                    wording::not_open(&title),
                );
                self.update_telegram(|state| state.drop_reply(reply.update_id));
                changed = true;
            }
        }
        if changed {
            self.telegram_live_replies = crate::telegram::store::load_in(&self.telegram_state_root)
                .replies
                .len();
        }
        changed
    }

    /// Multi-line text needs bracketed paste, which Copilot turns on once it is reading
    /// its composer; before that a newline would submit the first line alone.
    fn paste_ready(&self, session_id: &str, text: &str) -> bool {
        if !text.contains('\n') {
            return true;
        }
        self.mux
            .as_ref()
            .and_then(|mux| mux.pane_for_session(session_id).and_then(|id| mux.pane(id)))
            .is_some_and(crate::mux::Pane::bracketed_paste)
    }

    /// Type a reply into its session and tell the phone it landed.
    ///
    /// `steering` says the session is mid-turn: Copilot takes the text as it arrives,
    /// so the composer is not counted as occupied afterwards, and a second steer in the
    /// same turn is not made to wait behind the first.
    fn deliver_telegram_text(
        &mut self,
        reply: &crate::telegram::store::Reply,
        title: &str,
        steering: bool,
    ) {
        use crate::telegram::store::ReplyStatus;

        // Claim before typing. A Cancel tapped on the phone takes a reply out under
        // the same lock, so whichever of the two gets there first is the one that
        // counts: a reply marked Sent here cannot be cancelled, and one already
        // cancelled is not typed. Without this the text could go in and the phone
        // still hear "Cancelled".
        let claimed = crate::telegram::store::update_in(&self.telegram_state_root, |state| {
            match state.reply_mut(reply.update_id) {
                Some(held) if held.status == ReplyStatus::Planned => {
                    held.status = ReplyStatus::Sent;
                    true
                }
                _ => false,
            }
        })
        .unwrap_or(false);
        if !claimed {
            return;
        }
        let text = crate::notifications::sanitize_message(&reply.text);
        match self.inject_prompt_as(&reply.session_id, &text, !steering) {
            Ok(()) => {
                if let Some(pane) = self
                    .pane_for_session(&reply.session_id)
                    .and_then(|id| self.mux.as_mut()?.pane_mut(id))
                {
                    pane.note_phone_turn();
                }
                // Answering from the phone is reading: the result this tab was holding
                // for the user has been seen, on the phone. The mark would go anyway
                // once Copilot starts on the reply, but that is seconds away and does
                // not come at all when the composer is busy, so it goes now. The hand-
                // made mark stays: that is a reminder, not a result. The turn this
                // reply starts will mark the tab again when it ends unwatched, which
                // is right — that result the user has not seen yet.
                if let Some(pane) = self
                    .pane_for_session(&reply.session_id)
                    .and_then(|id| self.mux.as_mut()?.pane_mut(id))
                {
                    pane.acknowledge_attention();
                }
                self.telegram_react(reply.user_message_id);
                // The "Queued" notice, if there was one, now says so and loses its
                // Cancel; a button that can only answer "already delivered" misleads.
                if let Some(notice) = reply.queued_message_id {
                    self.telegram_edit(notice, crate::telegram::queue::wording::delivered(title));
                }
            }
            Err(error) => {
                // The pane went away between the check and the write.
                self.telegram_say(
                    &reply.session_id,
                    Some(reply.user_message_id),
                    crate::telegram::wording::not_open(title),
                );
                self.update_telegram(|state| state.drop_reply(reply.update_id));
                self.status_message = Some(format!("Could not deliver a Telegram reply: {error}"));
            }
        }
    }

    /// Whether the poller has recorded a pairing the open wizard is waiting for.
    pub fn telegram_pairing_arrived(&mut self) -> bool {
        let waiting = self
            .telegram_wizard
            .as_ref()
            .is_some_and(|wizard| wizard.pairing.is_some());
        if !waiting {
            return false;
        }
        let state = crate::telegram::store::load_in(&self.telegram_state_root);
        let Some(paired) = state.paired() else {
            return false;
        };
        if let Some(wizard) = self.telegram_wizard.as_mut() {
            wizard.pairing_arrived(paired);
        }
        self.telegram_wizard_to_config();
        true
    }

    pub fn open_telegram_wizard(&mut self) {
        self.settings_editing = None;
        self.settings_input.clear();
        self.telegram_wizard = Some(crate::telegram::wizard::Wizard::from_config(&self.config));
    }

    /// Copy what the wizard has established into the settings being edited.
    ///
    /// In memory only; the settings screen saves on close as it does for every toggle.
    /// Done after every step rather than at the end, so the poll loop — which follows
    /// `config` — starts as soon as a token checks out, which pairing needs.
    fn telegram_wizard_to_config(&mut self) {
        use crate::telegram::wizard::{StepKind, StepState};
        let Some(wizard) = self.telegram_wizard.as_ref() else {
            return;
        };
        if matches!(wizard.state_of(StepKind::Token), Some(StepState::Done(_))) {
            self.config.telegram_bot_token = wizard.token_input.trim().to_string();
        }
        if wizard.paired_now {
            self.config.telegram.enabled = true;
        }
        if let Some(paired) = wizard.paired {
            self.config.telegram.chat_id = Some(paired.chat_id);
            self.config.telegram.user_id = Some(paired.user_id);
            self.config.telegram.chat_mode = paired.mode;
        }
        self.config.telegram.content = wizard.content;
        self.config.telegram.replies = wizard.replies;
    }

    /// Close the wizard, keeping whatever it established.
    pub fn close_telegram_wizard(&mut self) {
        self.telegram_wizard_to_config();
        // A code nobody sent must not pair the next stranger who finds it later.
        let _ = crate::telegram::store::update_in(&self.telegram_state_root, |state| {
            if matches!(
                state.pairing,
                Some(crate::telegram::store::Pairing::Armed { .. })
            ) {
                state.pairing = None;
            }
        });
        self.telegram_wizard = None;
    }

    /// Enter on the wizard's current row.
    pub fn telegram_wizard_enter(&mut self) {
        use crate::telegram::wizard::StepKind;
        let api_base = self.config.telegram.api_base.clone();
        let Some(wizard) = self.telegram_wizard.as_mut() else {
            return;
        };
        let kind = wizard.current().kind;
        match kind {
            StepKind::Token => {
                // With a token in hand, Enter checks it; `e` is for changing it. Only an
                // empty field makes Enter start typing.
                if wizard.editing_token || !wizard.token_input.trim().is_empty() {
                    wizard.editing_token = false;
                    if let Some(message) = wizard.run_step(kind, &api_base) {
                        self.status_message = Some(message);
                    }
                } else {
                    wizard.editing_token = true;
                }
            }
            StepKind::Pair => self.telegram_wizard_arm_pairing(),
            StepKind::Rights | StepKind::Test => {
                if let Some(message) = wizard.run_step(kind, &api_base) {
                    self.status_message = Some(message);
                }
            }
            StepKind::Mode | StepKind::Content => {}
        }
        self.telegram_wizard_to_config();
    }

    /// Show a code and wait for it. The poller, in whichever CST holds the lock, is what
    /// sees it arrive; this only writes the code where that poller will look.
    fn telegram_wizard_arm_pairing(&mut self) {
        use crate::telegram::wizard::StepKind;
        let Some(wizard) = self.telegram_wizard.as_mut() else {
            return;
        };
        if let Some(blocker) = wizard.blocker(StepKind::Pair) {
            self.status_message = Some(blocker);
            return;
        }
        let code = crate::telegram::pairing_code();
        let expires_at = chrono::Utc::now() + crate::telegram::PAIRING_WINDOW;
        let armed = crate::telegram::store::update_in(&self.telegram_state_root, |state| {
            state.pairing = Some(crate::telegram::store::Pairing::Armed {
                code: code.clone(),
                expires_at,
            });
        });
        match armed {
            Ok(()) => wizard.await_pairing(code, expires_at),
            Err(error) => {
                self.status_message = Some(format!("Could not start pairing: {error}"));
            }
        }
    }

    /// Collect finished checks and notice an expired code. Called on the tick.
    pub fn poll_telegram_wizard(&mut self) -> bool {
        let Some(wizard) = self.telegram_wizard.as_mut() else {
            return false;
        };
        let mut changed = wizard.poll();
        if let Some(prompt) = wizard.pairing.as_ref() {
            if prompt.expires_at <= chrono::Utc::now() {
                wizard.pairing_expired();
                changed = true;
            }
        }
        if changed {
            self.telegram_wizard_to_config();
        }
        changed || self.telegram_pairing_arrived()
    }

    pub fn report_telegram_failure(&mut self, reason: String) -> bool {
        if self.telegram_notice.as_deref() == Some(reason.as_str()) {
            return false;
        }
        self.status_message = Some(reason.clone());
        self.telegram_notice = Some(reason);
        true
    }

    pub fn report_telegram_resumed(&mut self) -> bool {
        let Some(reason) = self.telegram_notice.take() else {
            return false;
        };
        // Recovery is not news, only the failure was. Saying "reachable again" every time
        // read as noise, and next to a reply confirmation it read as one. The failure line
        // is taken down if it is still up, so a fixed problem does not look current, and
        // nothing is put in its place.
        if self.status_message.as_deref() == Some(reason.as_str()) {
            self.status_message = None;
        }
        true
    }

    pub fn poll_notifications(&mut self) {
        let Some(worker) = self.notification_worker.as_ref() else {
            return;
        };
        while let Some(result) = worker.try_result() {
            self.notification_pending = self.notification_pending.saturating_sub(1);
            if let Err(error) = result.result {
                self.status_message = Some(format!("Notification failed: {error}"));
            }
        }
    }

    pub fn exit_waits_for_notifications(&mut self) -> bool {
        const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
        if self.notification_pending == 0 && self.telegram_pending == 0 {
            return false;
        }
        let started = *self
            .notification_drain_started
            .get_or_insert_with(Instant::now);
        if started.elapsed() < DRAIN_TIMEOUT {
            self.status_message =
                Some("Sending final phone notification before leaving...".to_string());
            true
        } else {
            false
        }
    }

    pub fn cancel_notification_drain(&mut self) {
        self.notification_drain_started = None;
    }

    /// Take the catalog scan's result if it has arrived; true when the list changed.
    pub fn poll_session_load(&mut self) -> bool {
        let Some(receiver) = self.session_load_receiver.as_ref() else {
            return false;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => Err("background worker stopped".to_string()),
            Err(mpsc::TryRecvError::Empty) => return false,
        };
        self.session_load_receiver = None;
        self.last_session_scan = Instant::now();
        let kind = self.session_load_kind;
        match (result, kind) {
            (Ok(sessions), SessionLoad::Startup) => self.apply_loaded_catalog(sessions),
            (Ok(sessions), SessionLoad::Refresh { requested }) => {
                let (added, removed) = self.apply_refreshed_catalog(sessions);
                if requested {
                    self.status_message = Some(refresh_summary(added, removed));
                }
            }
            (Err(error), SessionLoad::Startup) => {
                self.status_message = Some(format!("Cannot load sessions: {error}"));
            }
            (Err(error), SessionLoad::Refresh { requested }) => {
                // A timed rescan that fails leaves the list as it was, which is what
                // the user already had; a footer error every two minutes would only nag.
                if requested {
                    self.status_message = Some(format!("Cannot refresh sessions: {error}"));
                }
            }
        }
        self.sessions_changed_during_scan.clear();
        true
    }

    /// Replace the list with a fresh scan, returning how many sessions it added and
    /// removed.
    ///
    /// Unlike the startup scan, which only fills in around favorites, this is the disk
    /// correcting the list: renames, activity and deletions from elsewhere all win.
    fn apply_refreshed_catalog(&mut self, sessions: Vec<Session>) -> (usize, usize) {
        let selected_id = self.selected_session().map(|session| session.id.clone());
        let mut previous: HashMap<String, Session> = std::mem::take(&mut self.sessions)
            .into_iter()
            .map(|session| (session.id.clone(), session))
            .collect();
        let mut catalog = Vec::with_capacity(sessions.len() + previous.len());
        let mut added = 0;
        for mut session in sessions {
            match previous.remove(&session.id) {
                Some(current) if self.sessions_changed_during_scan.contains(&session.id) => {
                    catalog.push(current);
                }
                Some(current) => {
                    carry_session_details(&mut session, current);
                    catalog.push(session);
                }
                // Deleted after the worker read it; it must not come back as a ghost.
                None if !session.dir_path.join("workspace.yaml").is_file() => {}
                None => {
                    added += 1;
                    catalog.push(session);
                }
            }
        }
        // What the scan did not return was either created after its snapshot, caught
        // mid-rewrite so it failed to parse, or deleted. Only the last has no
        // workspace.yaml, and only the last should leave the list.
        let before = catalog.len() + previous.len();
        catalog.extend(
            previous
                .into_values()
                .filter(|session| session.dir_path.join("workspace.yaml").is_file()),
        );
        let removed = before - catalog.len();
        let scroll_offset = self.scroll_offset;
        self.sessions = catalog;
        self.rebuild_unique_projects();
        self.sort_sessions();
        if let Some(session_id) = selected_id {
            self.focus_session(&session_id);
        }
        // Re-filtering scrolls to the top. A rescan the user did not ask for must not
        // move the rows they are reading, so keep the old view while it still shows
        // the selection.
        if (scroll_offset..scroll_offset + self.visible_rows.max(1)).contains(&self.selected) {
            self.scroll_offset = scroll_offset;
        }
        (added, removed)
    }

    fn apply_loaded_catalog(&mut self, sessions: Vec<Session>) {
        let selected_id = self.selected_session().map(|session| session.id.clone());
        let mut previous: HashMap<String, Session> = std::mem::take(&mut self.sessions)
            .into_iter()
            .map(|session| (session.id.clone(), session))
            .collect();
        let mut catalog = Vec::with_capacity(sessions.len() + previous.len());
        for session in sessions {
            if let Some(current) = previous.remove(&session.id) {
                // Favorites and newly created panes can be refreshed while the worker is
                // scanning. Their in-memory metadata is newer than its snapshot.
                catalog.push(current);
            } else if session.dir_path.join("workspace.yaml").is_file() {
                // A session deleted after the worker read it must not come back as a ghost.
                catalog.push(session);
            }
        }
        // A session can be created while the worker is scanning. Keep anything merged
        // after its snapshot rather than making it briefly disappear at completion.
        catalog.extend(previous.into_values());
        self.sessions = catalog;
        self.rebuild_unique_projects();
        self.sort_sessions();
        if let Some(session_id) = selected_id {
            self.focus_session(&session_id);
        }
    }

    fn rebuild_unique_projects(&mut self) {
        let selected_project = self.unique_projects.get(self.project_selected).cloned();
        self.unique_projects = extract_unique_projects(&self.sessions, &self.config.projects);
        if let Some(project) = self.cwd_project.as_ref() {
            if !self
                .unique_projects
                .iter()
                .any(|known| known.eq_ignore_ascii_case(project))
            {
                self.unique_projects.insert(0, project.clone());
            }
        }
        // A hidden project is out of the project filter's list as well as the session
        // list, or it would still be there to scroll past. `H` brings both back.
        if !self.show_hidden_sessions {
            let hidden = self.config.hidden_projects.clone();
            self.unique_projects.retain(|project| {
                !hidden
                    .iter()
                    .any(|hidden| hidden.eq_ignore_ascii_case(project))
            });
        }
        self.project_selected = selected_project
            .as_ref()
            .and_then(|selected| {
                self.unique_projects
                    .iter()
                    .position(|project| project.eq_ignore_ascii_case(selected))
            })
            .unwrap_or_else(|| {
                self.project_selected
                    .min(self.unique_projects.len().saturating_sub(1))
            });
        self.refresh_project_labels();
    }

    fn refresh_project_labels(&mut self) {
        self.project_labels = project_labels::label_map(&self.unique_projects);
    }

    /// The name a project root is listed under. A root CST has not listed, such as a
    /// session's whose folder appeared since, gets its last component.
    pub fn project_label<'a>(&'a self, root: &'a str) -> &'a str {
        self.project_labels
            .get(root)
            .map(String::as_str)
            .unwrap_or_else(|| project_labels::short_name(root))
    }

    /// Persisted Copilot names are more useful in the pane switcher than OSC window
    /// titles, which can lag behind `/rename` and generated-name updates.
    pub fn pane_session_title<'a>(&'a self, session_id: &str, fallback: &'a str) -> &'a str {
        self.sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(Session::display_name)
            .filter(|title| *title != "(unnamed)")
            .unwrap_or(fallback)
    }

    pub fn move_up(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
            if self.selected < self.scroll_offset {
                self.scroll_offset = self.selected;
            }
        }
    }

    pub fn move_down(&mut self) {
        if self.selected + 1 < self.filtered_indices.len() {
            self.selected += 1;
            if self.selected >= self.scroll_offset + self.visible_rows {
                self.scroll_offset = self.selected - self.visible_rows + 1;
            }
        }
    }

    pub fn apply_filter(&mut self) {
        let matcher = SkimMatcherV2::default();
        // An id is usually pasted, and a paste often brings a space along.
        let id_query = self.search_query.trim().to_ascii_lowercase();
        let mut hidden_count = 0;

        let filtered = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                // A whole id names one session and nothing else, so it is found even
                // where the project filter or the hidden rules would leave it out:
                // CST often starts filtered to the folder it was run from, and an id
                // copied from somewhere else is rarely for that folder.
                if !id_query.is_empty() && s.id.eq_ignore_ascii_case(&id_query) {
                    return true;
                }
                let hidden = self.session_title_is_hidden(s)
                    || self.session_path_is_hidden(s)
                    || self.session_project_is_hidden(s);
                // Project filter
                if let Some(ref proj) = self.project_filter {
                    if !s.project_root.eq_ignore_ascii_case(proj) {
                        return false;
                    }
                }
                // Search filter
                if !self.search_query.is_empty() {
                    // Match fields independently. Concatenating them let a short query
                    // start in a title/path and finish in the UUID, so nearly every
                    // favorite in the same project appeared to match.
                    //
                    // The id is matched as a run of characters, not fuzzily. An id is
                    // 32 hex digits, so nearly any short word made of a-f and digits
                    // can be picked out of nearly any id in order, and a typed piece
                    // of an id matched every session instead of the one it belongs to.
                    let found = (!id_query.is_empty()
                        && s.id.to_ascii_lowercase().contains(&id_query))
                        || [s.display_name(), s.project_root.as_str(), s.cwd.as_str()]
                            .into_iter()
                            .any(|field| matcher.fuzzy_match(field, &self.search_query).is_some());
                    if !found {
                        return false;
                    }
                }
                // Counted last, so the number is of sessions that would be in this
                // very list: under a project filter or a search, hidden sessions
                // elsewhere are not what is missing from it.
                if hidden {
                    hidden_count += 1;
                }
                !hidden || self.show_hidden_sessions
            })
            .map(|(i, _)| i)
            .collect();
        self.filtered_indices = filtered;
        self.hidden_count = hidden_count;

        if self.project_filter.is_none() && self.search_query.is_empty() {
            // Favorites lead in the order the user arranged; everything else keeps the
            // selected sort, which the stable sort preserves.
            let mut ordered = std::mem::take(&mut self.filtered_indices);
            ordered.sort_by_key(|&index| {
                self.favorite_rank(&self.sessions[index].id)
                    .unwrap_or(usize::MAX)
            });
            self.filtered_indices = ordered;
        }

        // Reset selection if out of bounds
        if self.selected >= self.filtered_indices.len() {
            self.selected = self.filtered_indices.len().saturating_sub(1);
        }
        // From the top, unless that would leave the selection below the last row
        // drawn: the highlight is how the user knows where the keys will act.
        self.scroll_offset = (self.selected + 1).saturating_sub(self.visible_rows.max(1));
    }

    /// Filter again and start from the first row: for a change of what is being
    /// looked for, where the row number selected before means nothing in the new list.
    pub fn refilter_from_top(&mut self) {
        self.selected = 0;
        self.apply_filter();
    }

    /// Select the row `delta` away, stopping at either end, and scroll it into view.
    pub fn move_by(&mut self, delta: isize) {
        self.select_row(self.selected.saturating_add_signed(delta));
    }

    /// Select `row`, or the last row if the list is shorter, and scroll it into view.
    pub fn select_row(&mut self, row: usize) {
        let visible = self.visible_rows.max(1);
        self.selected = row.min(self.filtered_indices.len().saturating_sub(1));
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + visible {
            self.scroll_offset = self.selected + 1 - visible;
        }
    }

    /// Drop the search and the project filter, whichever are on, and say which were.
    ///
    /// One place for it, because the two narrow the list the same way and the user
    /// cannot be expected to know which one is hiding their sessions: `c` used to
    /// clear only the project filter and report "Filter cleared" over a list a search
    /// was still narrowing.
    pub fn clear_narrowing(&mut self) -> &'static str {
        let search = !std::mem::take(&mut self.search_query).is_empty();
        let project = self.project_filter.take().is_some();
        self.refilter_from_top();
        match (search, project) {
            (true, true) => "Search and filter cleared",
            (true, false) => "Search cleared",
            (false, true) => "Filter cleared",
            (false, false) => "Nothing to clear",
        }
    }

    /// Drop a search that is still narrowing the list. False when there was none.
    pub fn clear_search(&mut self) -> bool {
        if self.search_query.is_empty() {
            return false;
        }
        self.search_query.clear();
        self.refilter_from_top();
        true
    }

    fn session_title_is_hidden(&self, session: &Session) -> bool {
        let title = session.display_name().to_lowercase();
        self.config
            .hidden_title_prefixes
            .iter()
            .any(|prefix| !prefix.is_empty() && title.starts_with(&prefix.to_lowercase()))
    }

    fn session_path_is_hidden(&self, session: &Session) -> bool {
        self.config
            .hidden_path_prefixes
            .iter()
            .any(|prefix| path_has_prefix(&session.cwd, prefix))
    }

    /// Whether the session's project is one the user hid.
    ///
    /// Not while the list is filtered to that very project. CST starts filtered to the
    /// folder it was run from, and somebody who runs it inside a hidden project, or
    /// asks for one by name, wants its sessions and not an empty list with no reason
    /// given.
    fn session_project_is_hidden(&self, session: &Session) -> bool {
        if self
            .project_filter
            .as_deref()
            .is_some_and(|filter| filter.eq_ignore_ascii_case(&session.project_root))
        {
            return false;
        }
        self.project_is_hidden(&session.project_root)
    }

    pub fn project_is_hidden(&self, root: &str) -> bool {
        !root.is_empty()
            && self
                .config
                .hidden_projects
                .iter()
                .any(|hidden| hidden.eq_ignore_ascii_case(root))
    }

    /// What `h` would do to the highlighted session's project, for the footer: the
    /// same question `toggle_selected_project_hidden` asks, so the hint cannot name
    /// one thing while the key does the other. Nothing where the key does nothing.
    pub fn selected_project_hide_hint(&self) -> Option<&'static str> {
        let root = &self.selected_session()?.project_root;
        if root.is_empty() {
            None
        } else if self.project_is_hidden(root) {
            Some("Show project")
        } else {
            Some("Hide project")
        }
    }

    /// The hidden projects were rewritten by hand in Global Settings.
    pub fn hidden_projects_edited(&mut self) {
        self.rebuild_unique_projects();
        self.refresh_project_labels();
        self.apply_filter();
    }

    /// Whether anything is set that `H` would show.
    pub fn has_hidden_filters(&self) -> bool {
        !self.config.hidden_title_prefixes.is_empty()
            || !self.config.hidden_path_prefixes.is_empty()
            || !self.config.hidden_projects.is_empty()
    }

    /// Hide the highlighted session's project, or bring it back if it is hidden, and
    /// say what happened in words for the status line.
    ///
    /// Saved at once, as a favourite is: this is something done to the list, not a
    /// setting being edited. The message names the way back, because a whole project
    /// leaving the list on one key has to be undoable by somebody who pressed it by
    /// mistake and does not know what it did.
    pub fn toggle_selected_project_hidden(&mut self) -> anyhow::Result<Option<String>> {
        let Some(session) = self.selected_session() else {
            return Ok(None);
        };
        let root = session.project_root.clone();
        let session_id = session.id.clone();
        if root.is_empty() {
            // An empty entry would stand for every session without a project.
            return Ok(Some(
                "This session has no project folder to hide".to_string(),
            ));
        }
        // The way back is at the end of the message, and a long folder name would
        // push it past the edge of the screen.
        let label = crate::text::truncate_to_width(self.project_label(&root), 30);
        let previous = self.config.hidden_projects.clone();
        let was_hidden = self.project_is_hidden(&root);
        if was_hidden {
            self.config
                .hidden_projects
                .retain(|hidden| !hidden.eq_ignore_ascii_case(&root));
        } else {
            self.config.hidden_projects.push(root.clone());
        }
        if let Err(error) = self.save_config() {
            self.config.hidden_projects = previous;
            return Err(error);
        }
        let sessions = self
            .sessions
            .iter()
            .filter(|session| session.project_root.eq_ignore_ascii_case(&root))
            .count();
        let count = if sessions == 1 {
            "1 session".to_string()
        } else {
            format!("{sessions} sessions")
        };
        // Filtered to the project just hidden, its sessions would stay and the key
        // would seem to have done nothing.
        if !was_hidden
            && self
                .project_filter
                .as_deref()
                .is_some_and(|filter| filter.eq_ignore_ascii_case(&root))
        {
            self.project_filter = None;
        }
        self.rebuild_unique_projects();
        self.refresh_project_labels();
        // The row's place is kept, so the highlight lands on what followed the hidden
        // sessions; a session that is still listed keeps the highlight itself.
        self.apply_filter();
        self.focus_session(&session_id);
        Ok(Some(if was_hidden {
            format!("Showing project {label} again ({count})")
        } else if self.show_hidden_sessions {
            format!("Project {label} is hidden ({count}) · press h again to bring it back")
        } else {
            format!(
                "Hid project {label} ({count}) · H shows hidden sessions, h there brings it back"
            )
        }))
    }

    pub fn toggle_hidden_sessions(&mut self) -> bool {
        let selected_id = self.selected_session().map(|session| session.id.clone());
        self.show_hidden_sessions = !self.show_hidden_sessions;
        self.rebuild_unique_projects();
        self.refresh_project_labels();
        self.apply_filter();
        if let Some(session_id) = selected_id {
            self.focus_session(&session_id);
        }
        self.show_hidden_sessions
    }

    pub fn is_favorite(&self, session_id: &str) -> bool {
        self.favorite_rank(session_id).is_some()
    }

    /// True when `g` would actually start a reorder, so the footer only advertises
    /// the key while it works.
    pub fn selected_favorite_reorderable(&self) -> bool {
        self.favorites_section_active()
            && self
                .selected_session()
                .is_some_and(|session| self.favorite_rank(&session.id).is_some())
    }

    /// Position of a session within the user's favorite order, if it is one.
    pub fn favorite_rank(&self, session_id: &str) -> Option<usize> {
        self.config.favorites.iter().position(|id| id == session_id)
    }

    /// True when the list is showing the arranged favorites group.
    ///
    /// Grouping only applies to the unfiltered view, so a search or project filter
    /// leaves the chosen sort untouched.
    pub fn favorites_section_active(&self) -> bool {
        self.project_filter.is_none()
            && self.search_query.is_empty()
            && self
                .filtered_indices
                .iter()
                .any(|&index| self.is_favorite(&self.sessions[index].id))
    }

    /// Lines the list spends on group headers.
    ///
    /// Both the renderer and the scroll maths need this, and they must agree or the
    /// selection drifts out of view, so it is computed in exactly one place.
    pub fn list_header_lines(&self) -> usize {
        if !self.favorites_section_active() {
            return 0;
        }
        // `apply_filter` sorts favorites to the front, so counting the leading run is
        // exact and costs the size of the group rather than the whole list — this
        // runs on every frame.
        let favorites = self
            .filtered_indices
            .iter()
            .take_while(|&&index| self.is_favorite(&self.sessions[index].id))
            .count();
        // The trailing header only exists when ordinary sessions follow.
        1 + usize::from(favorites < self.filtered_indices.len())
    }

    pub fn toggle_selected_favorite(&mut self) -> anyhow::Result<Option<bool>> {
        let Some(session_id) = self.selected_session().map(|session| session.id.clone()) else {
            return Ok(None);
        };
        let was_favorite = self.is_favorite(&session_id);

        if was_favorite {
            let previous = self.config.favorites.clone();
            self.config.favorites.retain(|id| id != &session_id);
            if let Err(error) = self.save_config() {
                self.config.favorites = previous;
                return Err(error);
            }
        } else {
            self.add_favorite(&session_id)?;
        }

        self.apply_filter();
        self.focus_session(&session_id);

        Ok(Some(!was_favorite))
    }

    /// Make a session a favorite, whether or not Copilot has written it to disk yet.
    pub fn add_favorite(&mut self, session_id: &str) -> anyhow::Result<()> {
        if self.is_favorite(session_id) {
            return Ok(());
        }
        // New favorites land at the end so starring one never silently rearranges the
        // order the user already set.
        self.config.favorites.push(session_id.to_string());
        if let Err(error) = self.save_config() {
            self.config.favorites.pop();
            return Err(error);
        }
        Ok(())
    }

    pub fn forget_favorite(&mut self, session_id: &str) -> anyhow::Result<bool> {
        let Some(rank) = self.favorite_rank(session_id) else {
            return Ok(false);
        };
        let removed = self.config.favorites.remove(rank);
        if let Err(error) = self.save_config() {
            self.config.favorites.insert(rank, removed);
            return Err(error);
        }
        Ok(true)
    }

    /// Start or stop dragging the selected favorite through the order.
    ///
    /// Returns the message to show, or `None` when nothing was grabbed.
    pub fn toggle_favorite_grab(&mut self) -> Option<String> {
        if self.grabbed_favorite.take().is_some() {
            return Some("Order saved".to_string());
        }
        let session_id = self.selected_session()?.id.clone();
        if !self.is_favorite(&session_id) {
            return Some(
                "Only favorites can be reordered — press Space to add this one".to_string(),
            );
        }
        if !self.favorites_section_active() {
            return Some("Clear the filter and search to reorder favorites".to_string());
        }
        self.grabbed_favorite = Some(session_id);
        Some("Moving favorite — ↑/↓ to move, Enter or Esc to drop".to_string())
    }

    pub fn release_favorite_grab(&mut self) -> bool {
        self.grabbed_favorite.take().is_some()
    }

    /// Move the grabbed favorite one place up (`-1`) or down (`1`).
    ///
    /// Persists immediately, so the arrangement survives however the session ends —
    /// which is the whole point of arranging it.
    pub fn move_grabbed_favorite(&mut self, offset: isize) -> Option<String> {
        let session_id = self.grabbed_favorite.clone()?;
        let from = self.favorite_rank(&session_id)?;
        // Favorites whose session no longer exists stay in the config but never
        // appear in the list, so movement is measured in visible steps. Otherwise a
        // keypress could swap the row past an invisible neighbour and look stuck.
        let visible: Vec<usize> = self
            .config
            .favorites
            .iter()
            .enumerate()
            .filter(|(_, id)| self.sessions.iter().any(|session| &session.id == *id))
            .map(|(rank, _)| rank)
            .collect();
        let Some(to) = visible
            .iter()
            .position(|&rank| rank == from)
            .and_then(|position| position.checked_add_signed(offset))
            .and_then(|position| visible.get(position).copied())
        else {
            // Already at the end of the run; staying put is friendlier than wrapping.
            return None;
        };

        let previous = self.config.favorites.clone();
        let moved = self.config.favorites.remove(from);
        self.config.favorites.insert(to, moved);

        if let Err(error) = self.save_config() {
            self.config.favorites = previous;
            self.grabbed_favorite = None;
            return Some(format!("Failed to save order: {error}"));
        }

        self.apply_filter();
        self.focus_session(&session_id);
        None
    }

    /// Put the cursor on a session and scroll it into view.
    fn focus_session(&mut self, session_id: &str) {
        let Some(display_index) = self
            .filtered_indices
            .iter()
            .position(|&index| self.sessions[index].id == session_id)
        else {
            return;
        };
        self.selected = display_index;
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.visible_rows > 0 && self.selected >= self.scroll_offset + self.visible_rows {
            self.scroll_offset = self.selected + 1 - self.visible_rows;
        }
    }

    pub fn cycle_sort(&mut self) {
        self.sort_field = match self.sort_field {
            SortField::LastUsed => SortField::Created,
            SortField::Created => SortField::Name,
            SortField::Name => SortField::Project,
            SortField::Project => SortField::LastUsed,
        };
        self.sort_sessions();
    }

    fn sort_sessions(&mut self) {
        match self.sort_field {
            SortField::LastUsed => {
                self.sessions.sort_by(|a, b| {
                    let at = a.updated_at.or(a.created_at);
                    let bt = b.updated_at.or(b.created_at);
                    bt.cmp(&at)
                });
            }
            SortField::Created => {
                self.sessions
                    .sort_by(|a, b| b.created_at.cmp(&a.created_at));
            }
            SortField::Name => {
                self.sessions.sort_by(|a, b| {
                    a.display_name()
                        .to_lowercase()
                        .cmp(&b.display_name().to_lowercase())
                });
            }
            SortField::Project => {
                self.sessions
                    .sort_by(|a, b| a.project_root.cmp(&b.project_root));
            }
        }
        self.apply_filter();
    }

    /// Returns indices into `unique_projects` that match the current project search query.
    pub fn filtered_project_indices(&self) -> Vec<usize> {
        if self.project_search_query.is_empty() {
            return (0..self.unique_projects.len()).collect();
        }
        let matcher = SkimMatcherV2::default();
        self.unique_projects
            .iter()
            .enumerate()
            .filter(|(_, project)| {
                // The label, so whatever a row shows can be typed to find it.
                matcher
                    .fuzzy_match(self.project_label(project), &self.project_search_query)
                    .is_some()
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub fn set_project_filter(&mut self, project: Option<String>) {
        self.project_filter = project;
        self.refilter_from_top();
    }

    /// Open the dialog that adds a project, its path starting beside the project in
    /// view — a new project is most often a sibling of the one being worked in.
    pub fn begin_new_project(&mut self) {
        let start = match self.active_project() {
            Some(project) => Path::new(&project).parent().map(Path::to_path_buf),
            None => self.cwd.as_ref().map(PathBuf::from),
        };
        self.new_project = crate::new_project::NewProjectDialog::new(start);
        self.mode = Mode::NewProject;
    }

    /// Remember `directory` as a project even while it has no sessions, and filter the
    /// list to it so `n` starts the first one there. Returns the project as it is
    /// matched, which is the enclosing repository for a folder inside one.
    pub fn add_project(&mut self, directory: &Path) -> anyhow::Result<String> {
        let project = crate::session::loader::project_root_of_directory(directory);
        let known = self
            .config
            .projects
            .iter()
            .any(|added| added.eq_ignore_ascii_case(&project));
        if !known {
            self.config.projects.push(project.clone());
            if let Err(error) = self.save_config() {
                self.config.projects.pop();
                return Err(error);
            }
        }
        self.rebuild_unique_projects();
        self.set_project_filter(Some(project.clone()));
        Ok(project)
    }

    /// Record the directory `cst` was launched from. When that directory belongs to a
    /// Git project it becomes selectable in the project filter even if it has no
    /// sessions yet, and is auto-selected as the current filter.
    pub fn set_cwd_context(&mut self, cwd: String, auto_filter: bool) {
        let project = crate::session::loader::detect_project_root(&cwd);
        self.cwd = Some(cwd);

        let Some(project) = project else {
            return;
        };

        let known = self
            .unique_projects
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&project));
        if !known {
            self.unique_projects.insert(0, project.clone());
            self.refresh_project_labels();
        }
        self.cwd_project = Some(project.clone());

        if auto_filter {
            self.set_project_filter(Some(project));
        }
    }

    /// Project used by project-scoped actions: the active filter, falling back to the
    /// project of the launch directory.
    pub fn active_project(&self) -> Option<String> {
        self.project_filter
            .clone()
            .or_else(|| self.cwd_project.clone())
    }

    /// Project context for a command invoked from any surface.
    ///
    /// While attached, the focused pane is authoritative; the hidden session-list
    /// filter may still point at a different repository.
    pub fn command_project(&self) -> Option<String> {
        if let Some(project) = self.new_split_project() {
            return Some(project);
        }
        match self.view {
            View::Attached(_) => self
                .mux
                .as_ref()
                .and_then(|mux| mux.focused_pane())
                .map(|pane| pane.cwd.to_string_lossy().to_string()),
            View::List => self.active_project(),
        }
    }

    /// The project picked for a session being started into a split, which outranks
    /// every other notion of "here" until that session exists or the flow is left.
    fn new_split_project(&self) -> Option<String> {
        self.new_split
            .as_ref()
            .and_then(|new_split| new_split.project.clone())
    }

    /// Start choosing a brand-new session to open beside the focused one: first its
    /// project, then whether it runs as-is or in a worktree, both through the popups
    /// `n` already uses.
    pub fn begin_new_split_session(&mut self, direction: crate::mux::SplitDirection) {
        let Some(anchor) = self.mux.as_ref().and_then(|mux| mux.focused) else {
            return;
        };
        self.new_split = Some(NewSplit {
            direction,
            anchor,
            project: None,
        });
        self.project_search_query.clear();
        self.project_scroll_offset = 0;
        // Start on the focused session's project, the likeliest choice — and make sure
        // it is offered at all: a directory outside Git, or with no history yet, is in
        // no list of known projects, and the picker would have nothing to pick.
        let here = self
            .mux
            .as_ref()
            .and_then(|mux| mux.focused_pane())
            .map(|pane| {
                let cwd = pane.cwd.to_string_lossy().to_string();
                crate::session::loader::detect_project_root(&cwd).unwrap_or(cwd)
            });
        if let Some(here) = here.as_ref() {
            if !self
                .unique_projects
                .iter()
                .any(|project| project.eq_ignore_ascii_case(here))
            {
                self.unique_projects.insert(0, here.clone());
                self.refresh_project_labels();
            }
        }
        self.project_selected = here
            .and_then(|here| {
                self.filtered_project_indices()
                    .iter()
                    .position(|index| self.unique_projects[*index].eq_ignore_ascii_case(&here))
            })
            .unwrap_or(0);
        self.mode = Mode::FilterProject;
    }

    /// This instance's workspace as it stands, or `None` with nothing open.
    pub fn current_workspace_record(&self) -> Option<crate::recovery::WorkspaceRecord> {
        let mux = self.mux.as_ref()?;
        // A tab still waiting on its worktree has no session to resume yet, and
        // offering it to another CST would start one in a half-made checkout.
        let launched = || mux.panes.iter().filter(|pane| pane.is_launched());
        launched().next()?;
        Some(crate::recovery::WorkspaceRecord {
            pid: std::process::id(),
            started_at: self.instance_started_at,
            saved_at: chrono::Utc::now(),
            launch_dir: self.cwd.clone(),
            sessions: launched()
                .map(|pane| crate::recovery::RecordedSession {
                    session_id: pane.session_id.clone(),
                    cwd: pane.cwd.to_string_lossy().to_string(),
                    title: pane.title.clone(),
                })
                .collect(),
            focused_session_id: mux
                .focused_pane()
                .filter(|pane| pane.is_launched())
                .map(|pane| pane.session_id.clone()),
            windows: mux.save_windows(),
        })
    }

    /// Write this instance's workspace down if it has changed, or once a heartbeat has
    /// passed so other instances can tell it is still running. With nothing open the
    /// record goes: closing every tab means there is nothing to recover.
    pub fn save_workspace_record(&mut self) {
        let Some(root) = self.workspace_record_root.clone() else {
            return;
        };
        let Some(record) = self.current_workspace_record() else {
            if self.last_workspace_record.take().is_some() {
                crate::recovery::remove_in(&root, std::process::id(), self.instance_started_at);
            }
            return;
        };
        let unchanged = self
            .last_workspace_record
            .as_ref()
            .is_some_and(|last| last.same_workspace(&record));
        let heartbeat_due = self
            .last_workspace_record_at
            .is_none_or(|at| at.elapsed() >= crate::recovery::HEARTBEAT);
        if unchanged && !heartbeat_due {
            return;
        }
        if crate::recovery::write_in(&root, &record).is_ok() {
            self.last_workspace_record = Some(record);
            self.last_workspace_record_at = Some(std::time::Instant::now());
        }
    }

    /// Hand the workspace over to the CST taking this one's place after an update; it
    /// reopens these sessions itself, and must not be offered them as lost.
    pub fn forget_own_workspace_record(&mut self) {
        if let Some(root) = self.workspace_record_root.as_ref() {
            crate::recovery::remove_in(root, std::process::id(), self.instance_started_at);
        }
        self.last_workspace_record = None;
    }

    /// Look again for workspaces of closed CSTs that could be brought back.
    pub fn refresh_recoverable(&mut self) {
        let Some(root) = self.workspace_record_root.clone() else {
            return;
        };
        if self.mux.is_none() {
            // Recovering means hosting the sessions, which only the multiplexer does.
            self.recoverable.clear();
            return;
        }
        let state = self.copilot_home.join("session-state");
        let mux = self.mux.as_ref();
        self.recoverable = crate::recovery::recoverable_in(
            &root,
            (std::process::id(), self.instance_started_at),
            chrono::Utc::now(),
            crate::session::process::process_is_running,
            |session| {
                !crate::session::process::active_session_pids(&state.join(session)).is_empty()
            },
            |session| mux.is_some_and(|mux| mux.pane_for_session(session).is_some()),
        );
        self.recover_selected = self
            .recover_selected
            .min(self.recoverable.len().saturating_sub(1));
    }

    pub fn open_recover_workspace(&mut self) {
        self.refresh_recoverable();
        if self.recoverable.is_empty() {
            self.status_message = Some("No closed workspace to recover".to_string());
            return;
        }
        self.recover_selected = 0;
        self.mode = Mode::RecoverWorkspace;
    }

    /// Bring a closed workspace back: every session in it that is free to resume, in
    /// its tabs and layouts, focused where it was. Its record goes, since this
    /// instance's own now covers those sessions.
    pub fn recover_workspace(&mut self, index: usize) -> Result<()> {
        let Some(workspace) = self.recoverable.get(index).cloned() else {
            return Ok(());
        };
        let mut failed = Vec::new();
        for session in &workspace.sessions {
            let cwd = if Path::new(&session.cwd).is_dir() {
                session.cwd.clone()
            } else {
                // The directory may be gone — a removed worktree. Resume anyway, from
                // somewhere that exists, rather than lose the session.
                self.cwd.clone().unwrap_or_else(|| ".".to_string())
            };
            if let Err(error) =
                self.attach_session(&session.session_id, &cwd, session.title.clone())
            {
                failed.push(format!("'{}': {error}", session.title));
            }
        }
        if let Some(mux) = self.mux.as_mut() {
            mux.restore_windows(&workspace.record.windows);
            let focus = workspace
                .record
                .focused_session_id
                .as_deref()
                .and_then(|session| mux.pane_for_session(session))
                .or_else(|| {
                    workspace
                        .sessions
                        .first()
                        .and_then(|session| mux.pane_for_session(&session.session_id))
                });
            if let Some(id) = focus {
                mux.focus(id);
                self.view = View::Attached(id);
            }
        }
        let _ = std::fs::remove_file(&workspace.path);
        self.refresh_recoverable();
        let restored = workspace.sessions.len() - failed.len();
        self.status_message = Some(if failed.is_empty() {
            format!("Recovered {restored} session(s)")
        } else {
            format!(
                "Recovered {restored} session(s); could not resume {}",
                failed.join(", ")
            )
        });
        Ok(())
    }

    /// Drop a closed workspace from the list for good.
    pub fn forget_workspace(&mut self, index: usize) {
        if let Some(workspace) = self.recoverable.get(index) {
            let _ = std::fs::remove_file(&workspace.path);
        }
        self.refresh_recoverable();
        if self.recoverable.is_empty() {
            self.mode = Mode::Normal;
        }
    }

    /// A session just opened from the split picker joins the tab it was asked for,
    /// rather than keeping the tab of its own every new session opens in.
    pub(crate) fn join_pending_split(&mut self, id: crate::mux::PaneId) {
        let (Some(new_split), Some(mux)) = (self.new_split.take(), self.mux.as_mut()) else {
            return;
        };
        if mux.pane(new_split.anchor).is_some() {
            mux.focus(new_split.anchor);
            mux.split_with(new_split.direction, id);
        }
    }

    /// Directory to start a plain new session in.
    pub fn new_session_dir(&self) -> Option<String> {
        if let Some(project) = self.new_split_project() {
            return Some(project);
        }
        match self.view {
            View::Attached(_) => self
                .mux
                .as_ref()
                .and_then(|mux| mux.focused_pane())
                .map(|pane| pane.cwd.to_string_lossy().to_string()),
            View::List => self.active_project().or_else(|| self.cwd.clone()),
        }
    }

    /// Whether a worktree is possible where `n` would start a session. Only drawn when
    /// asked, so the walk up for `.git` is not paid on every frame of a full list.
    pub fn new_session_dir_is_in_git(&self) -> bool {
        self.new_session_dir()
            .is_some_and(|dir| crate::session::loader::detect_project_root(&dir).is_some())
    }

    /// Attach an existing Copilot session as a pane, or focus it if already attached.
    pub fn attach_session(&mut self, session_id: &str, cwd: &str, title: String) -> Result<()> {
        self.attach_session_replacing(session_id, cwd, title, None)
    }

    /// [`Self::attach_session`], putting the new pane exactly where `replacing` is —
    /// its slot in a split, or its place in the strip — and closing `replacing`.
    pub fn attach_session_replacing(
        &mut self,
        session_id: &str,
        cwd: &str,
        title: String,
        replacing: Option<crate::mux::PaneId>,
    ) -> Result<()> {
        if let Some(old) = replacing {
            self.reopen_session(session_id, cwd, title)?;
            if let Some(mux) = self.mux.as_mut() {
                if let Some(new) = mux.focused {
                    mux.replace_in_place(old, new);
                    self.view = View::Attached(new);
                }
            }
            return Ok(());
        }
        // A pane that already exited is not worth re-focusing; drop it and resume afresh.
        if let Some(mux) = self.mux.as_mut() {
            if let Some(existing) = mux.pane_for_session(session_id) {
                let running = mux.pane(existing).is_some_and(|pane| pane.is_running());
                if running {
                    mux.focus(existing);
                    self.view = View::Attached(existing);
                    return Ok(());
                }
                mux.remove(existing);
            }
        }
        self.reopen_session(session_id, cwd, title)
    }

    /// Open `session_id` in a new tab: through tmux if it is still alive there,
    /// otherwise by resuming it.
    fn reopen_session(&mut self, session_id: &str, cwd: &str, title: String) -> Result<()> {
        if let Some(reference) = tmux::find_live(session_id)? {
            return self.attach_tmux_session(reference, title);
        }
        self.tmux_sessions.remove(session_id);
        let (program, args) = manager::resume_command(session_id, &self.config, Path::new(cwd))?;
        self.spawn_pane(
            title,
            PathBuf::from(cwd),
            session_id.to_string(),
            program,
            args,
        )
    }

    /// The tab strip only earns its two rows once there is something to switch between.
    pub fn tab_bar_visible(&self) -> bool {
        self.mux.as_ref().is_some_and(|mux| mux.windows.len() > 1)
    }

    /// Open every inactive favorite as a pane, in the user's configured order.
    ///
    /// Focus lands on the first favorite opened rather than the last, so the arranged
    /// order is what the user sees when the panes finish spawning.
    pub fn open_favorites_as_panes(&mut self) -> String {
        let plan = crate::windows_terminal::build_launch_plan(&self.sessions, &self.config);
        let configured = self.config.favorites.len();
        let mut failed: Vec<String> = Vec::new();
        let mut launched = 0;
        let mut first: Option<crate::mux::PaneId> = None;

        for tab in plan.tabs {
            // The session's own cwd is used rather than the plan's validated directory,
            // matching how resuming a single session behaves when the path has moved.
            let cwd = self
                .sessions
                .iter()
                .find(|session| session.id == tab.session_id)
                .map(|session| session.cwd.clone())
                .unwrap_or_default();
            match self.attach_session(&tab.session_id, &cwd, tab.title.clone()) {
                Ok(()) => {
                    launched += 1;
                    if first.is_none() {
                        first = self.mux.as_ref().and_then(|mux| mux.focused);
                    }
                }
                Err(error) => failed.push(format!("{}: {error}", tab.title)),
            }
        }

        if let Some(id) = first {
            if let Some(mux) = self.mux.as_mut() {
                mux.focus(id);
            }
            self.view = View::Attached(id);
        }

        let report = crate::windows_terminal::FavoriteLaunchReport::new(
            configured,
            launched,
            plan.active,
            plan.stale,
        );
        let message = report.status_message_for("pane");
        if failed.is_empty() {
            message
        } else {
            format!("{message}; {} failed to open", failed.len())
        }
    }

    /// Start a brand new Copilot session as a pane, returning the id it was given.
    pub fn attach_new_session(&mut self, cwd: &str, title: String) -> Result<String> {
        let (program, args, session_id) =
            manager::new_session_command(&self.config, Path::new(cwd))?;
        self.spawn_pane(title, PathBuf::from(cwd), session_id.clone(), program, args)?;
        Ok(session_id)
    }

    pub fn attach_tmux_session(&mut self, reference: TmuxSessionRef, title: String) -> Result<()> {
        let (program, args) = tmux::attach_command(&reference);
        let session_id = reference.session_id.clone();
        self.spawn_pane(
            title,
            reference.cwd.clone(),
            session_id.clone(),
            program,
            args,
        )?;
        self.tmux_sessions.insert(session_id, reference);
        Ok(())
    }

    fn spawn_pane(
        &mut self,
        title: String,
        cwd: PathBuf,
        session_id: String,
        program: String,
        args: Vec<String>,
    ) -> Result<()> {
        let (rows, cols) = self.pane_size;
        let events_path = self.notification_events_path(&session_id);
        let terminal_light_mode = self.theme_name().terminal_light_mode();
        // Read now rather than cached at startup: `cst hooks install` from another
        // terminal should take effect on the next pane, not the next CST.
        let hooks_active = crate::hook_plugin::is_managed(&self.copilot_home);
        let Some(mux) = self.mux.as_mut() else {
            anyhow::bail!("Multiplexing is disabled");
        };
        let id = mux.allocate_id();
        // Sessions with no name yet would otherwise render as a blank tab and produce
        // messages like "Session '' exited".
        let title = match title.trim() {
            "" => format!("session {id}"),
            trimmed => trimmed.to_string(),
        };
        let workspace_session_id = session_id.clone();
        let pane = Pane::spawn(
            PaneSpec {
                id,
                title,
                cwd,
                session_id,
                program,
                args,
                events_path: Some(events_path),
                terminal_light_mode,
                hooks_active,
            },
            rows,
            cols,
            mux.events.clone(),
        )?;
        mux.push(pane);
        self.join_pending_split(id);
        self.view = View::Attached(id);
        self.restore_workspace_panels(id, &workspace_session_id);
        self.release_thread_notices_for(&workspace_session_id);
        Ok(())
    }

    /// Hand a session that has just been opened the replies that arrived while it was
    /// closed. See [`crate::threads::store::ThreadState::release_for_opened_session`].
    ///
    /// Done here because every way of opening a session — resuming it from the list,
    /// reattaching tmux, a restored workspace, accepting from the inbox — comes through
    /// this one function. The file is read before it is written: every CST notices a
    /// rewrite of it, and most sessions opened have nothing held.
    fn release_thread_notices_for(&mut self, session_id: &str) {
        if !crate::threads::store::load_in(&self.thread_state_root)
            .holds_for_closed_session(session_id)
        {
            return;
        }
        self.update_threads(|state| {
            state.release_for_opened_session(session_id, chrono::Utc::now());
        });
        self.refresh_thread_pending();
    }

    /// Open the tab a worktree session will run in, and create the worktree behind it.
    ///
    /// Creating one takes anywhere from a second to an hour — `.worktreeinclude` may
    /// name a virtualenv — so it happens on its own thread while the tab shows how far
    /// it has got, and every other tab stays usable. [`MuxEvent::WorktreeReady`] brings
    /// the result back, and the session starts in this same tab.
    pub fn open_worktree_tab(
        &mut self,
        project: String,
        branch: String,
        config: EffectiveWorktreeConfig,
        target: WorktreeLaunchTarget,
    ) -> Result<()> {
        let (rows, cols) = self.pane_size;
        let terminal_light_mode = self.theme_name().terminal_light_mode();
        let user_config = self.config.clone();
        let Some(mux) = self.mux.as_mut() else {
            anyhow::bail!("Multiplexing is disabled");
        };
        let id = mux.allocate_id();
        // Chosen now so the scratchpad and terminal opened while waiting already belong
        // to the session that will start here.
        let session_id = manager::new_session_id();
        let events = mux.events.clone();
        mux.push(Pane::unlaunched(
            id,
            branch.clone(),
            PathBuf::from(&project),
            session_id.clone(),
            rows,
            cols,
            terminal_light_mode,
            events.clone(),
        ));
        self.join_pending_split(id);
        self.view = View::Attached(id);
        self.restore_workspace_panels(id, &session_id);

        let progress = Arc::new(CreationProgress::default());
        self.preparing_worktrees.push(PreparingWorktree {
            pane: id,
            branch: branch.clone(),
            progress: Arc::clone(&progress),
            // Taken like the pending split: it belongs to this tab now, not the next.
            favorite: std::mem::take(&mut self.new_session_favorite),
        });
        std::thread::spawn(move || {
            let created = worktree::create_managed_worktree_reporting(
                Path::new(&project),
                &branch,
                &config,
                &progress,
            );
            let tmux = match (&created, target) {
                (Ok(created), WorktreeLaunchTarget::Tmux) => Some(manager::start_tmux_session_for(
                    &created.entry.path,
                    &branch,
                    &user_config,
                    &session_id,
                )),
                _ => None,
            };
            let _ = events.send(MuxEvent::WorktreeReady(
                id,
                Box::new(WorktreeOutcome { created, tmux }),
            ));
        });
        Ok(())
    }

    /// Call off the worktrees whose tabs have been closed.
    ///
    /// Checked from the main loop rather than wherever a tab is closed, because there
    /// are several of those and a tab that is gone is the one fact they all share. The
    /// worktree thread still reports back, and is answered then.
    pub fn cancel_orphaned_worktrees(&self) {
        for preparing in &self.preparing_worktrees {
            let open = self
                .mux
                .as_ref()
                .is_some_and(|mux| mux.pane(preparing.pane).is_some());
            if !open {
                preparing.progress.cancel();
            }
        }
    }

    /// The worktree being created behind a tab, if it is still waiting on one.
    pub fn preparing_worktree(&self, pane: crate::mux::PaneId) -> Option<&PreparingWorktree> {
        self.preparing_worktrees
            .iter()
            .find(|preparing| preparing.pane == pane)
    }

    /// Start a new Copilot session in a tab that was opened before it could run.
    pub fn launch_new_session_in(&mut self, id: crate::mux::PaneId, cwd: &Path) -> Result<()> {
        let session_id = self
            .mux
            .as_ref()
            .and_then(|mux| mux.pane(id))
            .map(|pane| pane.session_id.clone())
            .context("the tab was closed")?;
        let (program, args) = manager::new_session_command_for(&self.config, cwd, &session_id)?;
        self.launch_in(id, cwd, program, args)
    }

    /// Attach a tmux session in a tab that was opened before it could run.
    pub fn launch_tmux_in(
        &mut self,
        id: crate::mux::PaneId,
        reference: TmuxSessionRef,
    ) -> Result<()> {
        let (program, args) = tmux::attach_command(&reference);
        let cwd = reference.cwd.clone();
        self.launch_in(id, &cwd, program, args)?;
        self.tmux_sessions
            .insert(reference.session_id.clone(), reference);
        Ok(())
    }

    fn launch_in(
        &mut self,
        id: crate::mux::PaneId,
        cwd: &Path,
        program: String,
        args: Vec<String>,
    ) -> Result<()> {
        let session_id = self
            .mux
            .as_ref()
            .and_then(|mux| mux.pane(id))
            .map(|pane| pane.session_id.clone())
            .context("the tab was closed")?;
        let events_path = self.notification_events_path(&session_id);
        let terminal_light_mode = self.theme_name().terminal_light_mode();
        let hooks_active = crate::hook_plugin::is_managed(&self.copilot_home);
        let mux = self.mux.as_mut().context("Multiplexing is disabled")?;
        let events = mux.events.clone();
        let pane = mux.pane_mut(id).context("the tab was closed")?;
        pane.cwd = cwd.to_path_buf();
        pane.launch(
            PaneLaunch {
                program,
                args,
                events_path: Some(events_path),
                terminal_light_mode,
                hooks_active,
            },
            events,
        )
    }

    /// Leave the focused pane running and return to the session list.
    pub fn detach(&mut self) {
        if let Some(error) = self
            .scratchpad
            .as_mut()
            .and_then(|scratchpad| scratchpad.save().err())
        {
            self.status_message = Some(format!("Scratchpad save failed: {error}"));
        }
        self.terminal.unfocus();
        self.workspace_focus = WorkspaceFocus::Chat;
        self.view = View::List;
        if let Some(mux) = self.mux.as_mut() {
            mux.prefix_state = PrefixState::Idle;
        }
        self.refresh_live_pane_sessions();
        self.rescan_on_return();
    }

    /// Back on the list after a session: the moment someone looks for a session they
    /// just started elsewhere, so the next idle tick rescans.
    pub(crate) fn rescan_on_return(&mut self) {
        self.session_refresh_on_return = true;
    }

    /// `prefix q` — quit CST, ending direct panes and detaching tmux-backed panes.
    ///
    /// A live focused session may still be working, so quitting always confirms when
    /// any pane would be terminated. Exited panes can be dismissed immediately.
    pub fn request_quit_from_pane(&mut self) {
        let running = self
            .mux
            .as_mut()
            .map(|mux| {
                mux.reap();
                mux.running_count()
            })
            .unwrap_or(0);
        if running > 0 {
            self.confirm_quit = true;
        } else {
            self.should_quit = true;
        }
    }

    /// Panes owned by this instance, for marking rows in the session list.
    pub fn pane_for_session(&self, session_id: &str) -> Option<crate::mux::PaneId> {
        self.mux
            .as_ref()
            .and_then(|mux| mux.pane_for_session(session_id))
    }

    /// Whether a session is live in one of our panes. Exited panes are not marked, since
    /// the session is resumable again.
    pub fn has_running_pane_for(&self, session_id: &str) -> bool {
        self.mux.as_ref().is_some_and(|mux| {
            mux.pane_for_session(session_id)
                .and_then(|id| mux.pane(id))
                .is_some_and(|pane| pane.is_running())
        })
    }

    /// How long a wake-up blocked by user input waits before the user is asked.
    ///
    /// Working turns are exempt: legitimate autonomous work can take much longer.
    /// A draft left on screen while somebody goes to lunch must not hide a queued reply
    /// indefinitely.
    const WAKE_PATIENCE_SECS: i64 = 300;

    /// How stale a waiting notice's clock may get while its pane works before it is
    /// restarted. Restarting on every pass would rewrite `threads.json` several times a
    /// second for the length of the turn; this costs at most a minute of patience.
    const WORKING_CLOCK_SLACK_SECS: i64 = 60;

    /// Act on the notices the watcher wrote down, now that pane state is knowable.
    ///
    /// The watcher settles *whether* a comment should reach a session and records that
    /// decision on disk; only the UI thread can see whether the session has a running
    /// pane, whether it is busy, and whether somebody is typing into it. Splitting it
    /// this way is also what makes a restart harmless: the decision outlives the process
    /// that made it, so a notice planned just before a crash is still delivered after.
    pub fn apply_thread_notices(&mut self) -> bool {
        self.refresh_thread_pending();
        self.flush_thread_wakes()
    }

    /// Deliver what can be delivered, and give up on what has waited too long.
    ///
    /// Called on every idle tick as well as on events, because a pane holding an
    /// abandoned draft emits nothing at all. The counter is what keeps that affordable:
    /// an install with no notices costs one `stat` a pass, which is also how a notice
    /// written by another CST is noticed — that one announces nothing to this process.
    pub fn flush_thread_wakes(&mut self) -> bool {
        let discovered =
            crate::threads::store::modified_in(&self.thread_state_root) != self.thread_state_seen;
        if discovered {
            // Reported as a change even if nothing here gets delivered: another CST may
            // have put something in the inbox, and the badge should show it now.
            self.refresh_thread_pending();
        }
        if self.thread_live_notices == 0 {
            return discovered;
        }
        let live: Vec<(String, crate::threads::ThreadRef, bool, i64)> =
            crate::threads::store::load_in(&self.thread_state_root)
                .notices
                .iter()
                .filter_map(|notice| {
                    let sent = match notice.status {
                        crate::threads::NoticeStatus::Planned => false,
                        crate::threads::NoticeStatus::Sent => true,
                        // Already in front of the user; nothing to do without them.
                        crate::threads::NoticeStatus::Waiting { .. } => return None,
                    };
                    Some((
                        notice.session_id.clone(),
                        notice.thread.clone(),
                        sent,
                        notice.age_seconds(),
                    ))
                })
                .collect();
        if live.is_empty() {
            return discovered;
        }

        let mut changed = false;
        let mut hosted = None;
        for (session_id, thread, sent, age) in live {
            if sent {
                if self.pane_for_session(&session_id).is_none() {
                    if !self.session_open_elsewhere(&session_id, &mut hosted) {
                        // Whoever had it in a composer has closed it unread, or quit.
                        // Queued again, it reaches the inbox like any reply for a closed
                        // session; dropped, as it used to be, nobody hears of it again.
                        self.update_threads(|state| {
                            if let Some(notice) = state.notice_mut(&session_id, &thread) {
                                notice.status = crate::threads::NoticeStatus::Planned;
                                notice.planned_at = chrono::Utc::now();
                            }
                        });
                        changed = true;
                    }
                    // Otherwise another CST has it in its pane, and only that one can
                    // see when the composer empties.
                    continue;
                }
                // Written into the composer already. It keeps holding this session's
                // slot until the composer is empty again, which is the evidence that a
                // turn actually took it — otherwise the next notice would be typed on
                // top of this one and the two would arrive as one unreadable message.
                if self.composer_is_free(&session_id) {
                    self.update_threads(|state| state.drop_notice(&session_id, &thread));
                    changed = true;
                }
                continue;
            }
            if !self.has_running_pane_for(&session_id) {
                if age < Self::WAKE_PATIENCE_SECS
                    && self.session_open_elsewhere(&session_id, &mut hosted)
                {
                    // Every CST watches the same threads, so the one that saw this first
                    // is often not the one hosting the session. Leave it for that one,
                    // with the same patience a busy pane of our own would get: a session
                    // open in a bare terminal has nobody to deliver to, and still has to
                    // reach the user in the end.
                    continue;
                }
                // Never start a session unasked. It becomes something the user can
                // approve, with an age, so a stalled correspondence stays visible.
                self.hold_thread_message(
                    &session_id,
                    &thread,
                    crate::threads::PendingReason::SessionClosed,
                );
                changed = true;
                continue;
            }
            // A long turn is not a closed session. Keep its persisted notice eligible
            // until the ready hook arrives instead of requiring a new comment to retry.
            //
            // The clock restarts while it waits, so patience is measured from the end
            // of the turn. Otherwise a turn that ends on a question for the user, or
            // with a draft in the composer, would hold the notice at once instead of
            // after the usual five minutes. The cost is that a turn which never ends
            // keeps the notice queued for as long as it runs; the session list already
            // shows that session as working, which is where somebody would look.
            if self
                .mux
                .as_ref()
                .and_then(|mux| {
                    mux.pane_for_session(&session_id)
                        .and_then(|id| mux.pane(id))
                })
                .is_some_and(|pane| pane.is_working())
            {
                if age >= Self::WORKING_CLOCK_SLACK_SECS {
                    self.update_threads(|state| {
                        if let Some(notice) = state.notice_mut(&session_id, &thread) {
                            notice.planned_at = chrono::Utc::now();
                        }
                    });
                }
                continue;
            }
            // Readiness is re-asked per notice rather than decided once up front:
            // delivering one occupies that pane's composer, so a second notice for the
            // same session has to wait for the next pass.
            if self.session_ready_for_wake(&session_id) {
                match self.deliver_thread_pointer(&session_id, &thread) {
                    Ok(()) => self.update_threads(|state| {
                        if let Some(notice) = state.notice_mut(&session_id, &thread) {
                            notice.status = crate::threads::NoticeStatus::Sent;
                        }
                    }),
                    Err(error) => {
                        // The pane went away between the check and the write. Hand it to
                        // the user rather than dropping it silently.
                        self.hold_thread_message(
                            &session_id,
                            &thread,
                            crate::threads::PendingReason::SessionClosed,
                        );
                        self.status_message = Some(format!("Could not wake the session: {error}"));
                    }
                }
                changed = true;
            } else if age >= Self::WAKE_PATIENCE_SECS {
                // A draft or user-action prompt left unattended must not swallow the
                // message in silence.
                self.hold_thread_message(
                    &session_id,
                    &thread,
                    crate::threads::PendingReason::SessionClosed,
                );
                changed = true;
            }
        }
        if changed {
            self.refresh_thread_pending();
        }
        changed || discovered
    }

    /// Whether a session is open in some process other than our panes.
    ///
    /// Two sources, because each misses something. Another CST's workspace record names
    /// a tab from the moment it opens, but knows nothing of a session in a plain
    /// terminal. Copilot's lock covers every process, but only once the session has run a
    /// turn since it was opened, so a tab resumed after a restart and not used yet would
    /// look closed. `hosted` holds the records, read once per pass rather than per notice.
    ///
    /// The lock is read from the session directory rather than `self.sessions`, which can
    /// predate a session another CST started a minute ago.
    fn session_open_elsewhere(
        &self,
        session_id: &str,
        hosted: &mut Option<std::collections::HashSet<String>>,
    ) -> bool {
        hosted
            .get_or_insert_with(|| self.sessions_hosted_elsewhere())
            .contains(session_id)
            || crate::session::loader::session_is_active(
                &self.copilot_home.join("session-state").join(session_id),
            )
    }

    /// Sessions with a tab in another running CST, by the workspace records they keep.
    pub fn sessions_hosted_elsewhere(&self) -> std::collections::HashSet<String> {
        self.workspace_record_root
            .as_ref()
            .map(|root| {
                crate::recovery::hosted_elsewhere_in(
                    root,
                    (std::process::id(), self.instance_started_at),
                    chrono::Utc::now(),
                    crate::session::process::process_is_running,
                )
            })
            .unwrap_or_default()
    }

    fn update_threads(&self, change: impl FnOnce(&mut crate::threads::store::ThreadState)) {
        let _ = crate::threads::store::update_in(&self.thread_state_root, change);
    }

    /// Whether a session's composer has been emptied since a notice was written into it.
    ///
    /// Only asked about a session with a pane here; one without is settled before this,
    /// by whether its composer still exists anywhere.
    fn composer_is_free(&self, session_id: &str) -> bool {
        self.mux
            .as_ref()
            .and_then(|mux| mux.pane_for_session(session_id).and_then(|id| mux.pane(id)))
            .is_none_or(|pane| !pane.has_draft())
    }

    /// Whether a working session can take a message that steers its turn: the same as
    /// [`Self::session_ready_for_wake`] without the turn having to be over.
    fn session_ready_for_steer(&self, session_id: &str) -> bool {
        self.mux
            .as_ref()
            .and_then(|mux| mux.pane_for_session(session_id).and_then(|id| mux.pane(id)))
            .is_some_and(|pane| {
                pane.is_running()
                    && !pane.is_blank()
                    && !pane.requires_user_action()
                    && !pane.has_draft()
            })
    }

    /// Whether a session can be written to without corrupting what it is doing.
    fn session_ready_for_wake(&self, session_id: &str) -> bool {
        self.mux
            .as_ref()
            .and_then(|mux| mux.pane_for_session(session_id).and_then(|id| mux.pane(id)))
            .is_some_and(|pane| {
                pane.is_running()
                    // A session that has just been opened has drawn nothing yet, and
                    // what is written before Copilot is reading its composer has nowhere
                    // to land. Reopening a session releases its held replies at the
                    // moment the pane is spawned, so this is the normal case for them.
                    && !pane.is_blank()
                    && !pane.is_working()
                    && !pane.requires_user_action()
                    // An idle agent is not the same as an idle pane. Writing while the
                    // user has a half-typed message in the composer appends to it and
                    // then submits the pair, which both mangles what they wrote and
                    // sends it before they meant to.
                    && !pane.has_draft()
            })
    }

    /// Hand a session the pointer, and press Enter so it actually starts a turn.
    ///
    /// `send_prompt_snippet` pastes without submitting, which is right for a snippet the
    /// user is about to edit and wrong here — nobody is sitting in front of this pane.
    fn deliver_thread_pointer(
        &mut self,
        session_id: &str,
        thread: &crate::threads::ThreadRef,
    ) -> Result<()> {
        let pointer = crate::threads::wake_pointer(thread);
        self.inject_prompt(session_id, &pointer)?;
        // Only after the typing succeeded: a refused injection must not leave the next
        // turn the user starts marked as CST's and so end in silence.
        if let Some(pane) = self
            .pane_for_session(session_id)
            .and_then(|id| self.mux.as_mut()?.pane_mut(id))
        {
            pane.note_automated_turn();
        }
        // The turn this starts ends quietly, so this line is the phone's one word about
        // it: the session is busy because of a comment, here is the thread. The link
        // only; the comment's text never goes anywhere.
        let title = self.telegram_session_title(session_id);
        self.telegram_tell(
            session_id,
            &title,
            crate::telegram::wording::thread_wake(&title, &thread.url()),
        );
        Ok(())
    }

    /// A line from CST about a session, to the phone. In a forum it goes in the
    /// session's topic, which is made if the session has not spoken yet.
    fn telegram_tell(&mut self, session_id: &str, title: &str, text: String) {
        let telegram = &self.config.telegram;
        let (true, Some(chat_id)) = (telegram.enabled, telegram.chat_id) else {
            return;
        };
        let token = self.config.telegram_bot_token.trim().to_string();
        if token.is_empty() {
            return;
        }
        let outbound = crate::telegram::worker::Outbound {
            token,
            api_base: telegram.api_base.clone(),
            chat_id,
            mode: telegram.chat_mode,
            job: crate::telegram::worker::OutboundJob::Tell {
                session_id: session_id.to_string(),
                title: title.to_string(),
                text,
            },
        };
        self.send_telegram(outbound);
    }

    /// Type text into a session's composer and submit it.
    ///
    /// Shared by thread wake-ups and Telegram replies. The caller has decided the pane
    /// can take it; this only does the typing.
    fn inject_prompt(&mut self, session_id: &str, text: &str) -> Result<()> {
        self.inject_prompt_as(session_id, text, true)
    }

    /// `occupies_composer` is false when the session is mid-turn and takes the text at
    /// once, so nothing is left sitting there for a later notice to queue behind.
    fn inject_prompt_as(
        &mut self,
        session_id: &str,
        text: &str,
        occupies_composer: bool,
    ) -> Result<()> {
        let Some(pane_id) = self.pane_for_session(session_id) else {
            anyhow::bail!("the session is no longer open");
        };
        let Some(mux) = self.mux.as_mut() else {
            anyhow::bail!("multiplexing is disabled");
        };
        let Some(pane) = mux.pane_mut(pane_id) else {
            anyhow::bail!("the session is no longer open");
        };
        pane.send_prompt_snippet(text)?;
        pane.send_key(&crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ))?;
        // Pressing Enter is not the same as the message being taken. Copilot leaves it in
        // the composer while it is busy in a way the hooks do not report — an autopilot
        // run working through background agents, say. The composer counts as occupied
        // until a turn actually starts, so the next notice waits rather than stacking.
        if occupies_composer {
            pane.note_injection();
        }
        // An injection is the user's unless the caller says otherwise afterwards (a
        // thread wake-up does); a Telegram reply is the user speaking and must end loud.
        pane.clear_automated_turn();
        Ok(())
    }

    /// Re-read the notices from disk: what the user is asked about, and what is in hand.
    pub fn refresh_thread_pending(&mut self) {
        // Timed before reading, so a save that lands in between reads as a change on the
        // next pass instead of being taken as already seen.
        self.thread_state_seen = crate::threads::store::modified_in(&self.thread_state_root);
        let notices = crate::threads::store::load_in(&self.thread_state_root).notices;
        self.thread_live_notices = notices
            .iter()
            .filter(|notice| !notice.is_waiting_for_user())
            .count();
        self.thread_pending = notices
            .into_iter()
            .filter(crate::threads::Notice::is_waiting_for_user)
            .collect();
    }

    /// What is waiting on the user for one session, if anything.
    pub fn thread_pending_for(&self, session_id: &str) -> Option<&crate::threads::Notice> {
        self.thread_pending
            .iter()
            .filter(|notice| notice.session_id == session_id)
            .min_by_key(|notice| notice.planned_at)
    }

    /// Stop trying to deliver a notice, and put it in front of the user instead.
    fn hold_thread_message(
        &mut self,
        session_id: &str,
        thread: &crate::threads::ThreadRef,
        reason: crate::threads::PendingReason,
    ) {
        self.update_threads(|state| {
            // Only ever changes a notice that is still there. If it went while this pass
            // was deciding — `cst thread leave` running in the agent's own shell — then
            // the agent has said the thread no longer concerns it, and re-creating the
            // notice would put back exactly what it asked to be rid of.
            if let Some(notice) = state.notice_mut(session_id, thread) {
                notice.status = crate::threads::NoticeStatus::Waiting { reason };
            }
        });
        self.refresh_thread_pending();
    }

    /// Open the list of messages waiting on the user.
    pub fn open_thread_inbox(&mut self) {
        self.refresh_thread_pending();
        self.thread_inbox = Some(0);
    }

    pub fn thread_inbox_move(&mut self, delta: isize) {
        let Some(selected) = self.thread_inbox else {
            return;
        };
        if self.thread_pending.is_empty() {
            return;
        }
        let last = self.thread_pending.len() - 1;
        let next = (selected as isize + delta).clamp(0, last as isize) as usize;
        self.thread_inbox = Some(next);
    }

    /// Accept the selected message: open its session if need be, and hand it the pointer.
    ///
    /// This is the only path that starts a session because of a GitHub comment, and it
    /// exists so that starting one is always something the user chose.
    pub fn thread_inbox_accept(&mut self) -> Result<()> {
        let Some(selected) = self.thread_inbox else {
            return Ok(());
        };
        let Some(pending) = self.thread_pending.get(selected).cloned() else {
            return Ok(());
        };

        if !self.has_running_pane_for(&pending.session_id) {
            let session = self
                .sessions
                .iter()
                .find(|session| session.id == pending.session_id)
                .cloned();
            let Some(session) = session else {
                anyhow::bail!("That session no longer exists");
            };
            let title = session.display_name().to_string();
            self.attach_session(&session.id, &session.cwd, title)?;
        }

        // Put back in the queue rather than written straight out: a session that has
        // only just been resumed is still starting up, and the queue already knows how
        // to wait for it. The clock restarts here, because the patience deadline should
        // measure how long *this* attempt has been waiting, not how long the message sat
        // in the inbox before the user got to it.
        self.update_threads(|state| {
            if let Some(notice) = state.notice_mut(&pending.session_id, &pending.thread) {
                notice.status = crate::threads::NoticeStatus::Planned;
                notice.planned_at = chrono::Utc::now();
            }
        });
        self.refresh_thread_pending();
        self.reselect_inbox();
        self.flush_thread_wakes();
        Ok(())
    }

    /// Drop the selected message without running anything.
    pub fn thread_inbox_dismiss(&mut self) {
        if let Some(selected) = self.thread_inbox {
            self.thread_dismiss(selected);
        }
    }

    fn thread_dismiss(&mut self, index: usize) {
        let Some(pending) = self.thread_pending.get(index).cloned() else {
            return;
        };
        self.update_threads(|state| {
            state.drop_notice(&pending.session_id, &pending.thread);
        });
        self.refresh_thread_pending();
        self.reselect_inbox();
    }

    /// Keep the inbox cursor pointing at something after a row leaves the list.
    fn reselect_inbox(&mut self) {
        if self.thread_pending.is_empty() {
            self.thread_inbox = None;
        } else if let Some(selected) = self.thread_inbox {
            self.thread_inbox = Some(selected.min(self.thread_pending.len() - 1));
        }
    }

    /// Say why the thread watcher is not working, once per distinct reason.
    ///
    /// The reason is shown as the watcher wrote it, because only the watcher knows
    /// whether it is still trying. A fixed "paused" in front read as though watching
    /// had stopped, when an unreachable GitHub is retried until it answers.
    pub fn report_thread_watch_failure(&mut self, reason: String) -> bool {
        if self.thread_watch_notice.as_deref() == Some(reason.as_str()) {
            return false;
        }
        self.status_message = Some(reason.clone());
        self.thread_watch_notice = Some(reason);
        true
    }

    /// Say that watching got through again, if the user was told it had not.
    ///
    /// Also forgets the last failure, so the next outage is reported even when GitHub
    /// fails it with the very same words.
    pub fn report_thread_watch_resumed(&mut self) -> bool {
        if self.thread_watch_notice.take().is_none() {
            return false;
        }
        self.status_message = Some("Thread watching reached GitHub again".to_string());
        true
    }

    pub fn sort_label(&self) -> &str {
        match self.sort_field {
            SortField::LastUsed => "Last Used",
            SortField::Created => "Created",
            SortField::Name => "Name",
            SortField::Project => "Project",
        }
    }

    pub fn poll_update(&mut self) {
        self.poll_update_install();
        if self.update_info.is_some() && !self.update_check_requested {
            return;
        }
        let Some(rx) = self.update_receiver.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(result)) => {
                self.update_info = result;
                if self.update_check_requested {
                    if self.update_info.is_some() {
                        self.prepare_update_restart();
                    } else {
                        self.set_update_notice("No update available");
                    }
                }
                self.update_receiver = None;
                self.update_check_requested = false;
            }
            Ok(Err(error)) => {
                if self.update_check_requested {
                    self.set_update_notice(format!("Update check failed: {error}"));
                }
                self.update_receiver = None;
                self.update_check_requested = false;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                if self.update_check_requested {
                    self.set_update_notice("Update check failed: background worker stopped");
                }
                self.update_receiver = None;
                self.update_check_requested = false;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    pub fn request_update(&mut self) {
        if self.confirm_update_restart {
            return;
        }
        if self.update_install_receiver.is_some() {
            self.set_update_notice("Update installation is already running...");
        } else if self.installed_update_version.is_some() || self.update_info.is_some() {
            self.prepare_update_restart();
        } else if !self.update_check_requested {
            self.update_receiver = Some(crate::updater::force_check_for_updates_async());
            self.update_check_requested = true;
            self.set_update_notice("Checking for updates...");
        } else {
            self.set_update_notice("Already checking for updates...");
        }
    }

    fn prepare_update_restart(&mut self) {
        let request = self.running_sessions_for_restart();
        if request.panes.is_empty() {
            self.begin_confirmed_update_restart(request);
        } else {
            let count = request.panes.len();
            self.confirm_update_restart = true;
            self.set_update_notice(format!(
                "Update ready; confirm restart of {count} running session{}",
                if count == 1 { "" } else { "s" }
            ));
        }
    }

    fn running_sessions_for_restart(&mut self) -> UpdateRestartRequest {
        if let Some(mux) = self.mux.as_mut() {
            mux.reap();
        }
        self.restart_resources()
    }

    fn restart_resources(&self) -> UpdateRestartRequest {
        let mut terminals: HashMap<String, (String, String, u64)> = self
            .terminal
            .running_sessions()
            .into_iter()
            .map(|(session_id, cwd, title, generation)| (session_id, (cwd, title, generation)))
            .collect();
        let mut panes = Vec::new();
        if let Some(mux) = self.mux.as_ref() {
            for pane in &mux.panes {
                let terminal = terminals.remove(&pane.session_id);
                if pane.is_running() || terminal.is_some() {
                    panes.push(UpdateRestartPane {
                        pane_id: Some(pane.id),
                        copilot_running: pane.is_running(),
                        terminal_generation: terminal.as_ref().map(|(_, _, value)| *value),
                        session_id: pane.session_id.clone(),
                        cwd: pane.cwd.clone(),
                        title: pane.title.clone(),
                    });
                }
            }
        }
        let mut terminal_only: Vec<_> = terminals.into_iter().collect();
        terminal_only.sort_by(|left, right| left.0.cmp(&right.0));
        panes.extend(
            terminal_only
                .into_iter()
                .map(|(session_id, (cwd, title, generation))| UpdateRestartPane {
                    pane_id: None,
                    copilot_running: false,
                    terminal_generation: Some(generation),
                    session_id,
                    cwd: PathBuf::from(cwd),
                    title,
                }),
        );

        let focused_session_id = self
            .mux
            .as_ref()
            .and_then(|mux| mux.focused_pane())
            .map(|pane| pane.session_id.as_str())
            .filter(|session_id| panes.iter().any(|pane| pane.session_id == *session_id))
            .or_else(|| {
                self.terminal
                    .active_session_id()
                    .filter(|session_id| panes.iter().any(|pane| pane.session_id == *session_id))
            })
            .map(str::to_string);
        let windows = self
            .mux
            .as_ref()
            .map(crate::mux::MuxState::save_windows)
            .unwrap_or_default();
        UpdateRestartRequest {
            panes,
            focused_session_id,
            windows,
        }
    }

    pub fn update_restart_titles(&self) -> Vec<String> {
        self.restart_resources()
            .panes
            .into_iter()
            .map(|pane| pane.title)
            .collect()
    }

    pub fn confirm_update_and_restart(&mut self) {
        if !self.confirm_update_restart {
            return;
        }
        self.confirm_update_restart = false;
        let request = self.running_sessions_for_restart();
        self.begin_confirmed_update_restart(request);
    }

    pub fn cancel_update_restart(&mut self) {
        self.confirm_update_restart = false;
        self.restart_after_update = None;
        self.update_restart_requested = false;
        self.cancel_notification_drain();
        self.set_update_notice("Update cancelled");
    }

    pub fn cancel_update_restart_after_failure(&mut self, message: impl Into<String>) {
        self.confirm_update_restart = false;
        self.restart_after_update = None;
        self.update_restart_requested = false;
        self.cancel_notification_drain();
        self.set_update_notice(message);
    }

    pub fn cancel_update_restart_for_user_action(&mut self) {
        self.confirm_update_restart = false;
        self.restart_after_update = None;
        self.update_restart_requested = false;
        self.cancel_notification_drain();
    }

    fn begin_confirmed_update_restart(&mut self, request: UpdateRestartRequest) {
        let session_count = request.panes.len();
        self.restart_after_update = Some(request);
        self.update_restart_requested = true;
        if let Some(version) = self.installed_update_version.clone() {
            self.should_quit = false;
            self.set_update_notice(format!("Restarting CST into v{version}..."));
            return;
        }
        self.begin_update_install();
        if session_count > 0 {
            self.set_update_notice(format!(
                "Installing update; {session_count} running session{} will reopen after restart...",
                if session_count == 1 { "" } else { "s" }
            ));
        }
    }

    pub fn clear_update_notice(&mut self) {
        self.update_notice = None;
    }

    fn set_update_notice(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.status_message = Some(message.clone());
        self.update_notice = Some(message);
    }

    pub fn update_installing(&self) -> bool {
        self.update_install_receiver.is_some()
    }

    pub fn update_restart_ready(&self) -> bool {
        self.restart_after_update.is_some()
            && self.installed_update_version.is_some()
            && self.update_install_receiver.is_none()
    }

    pub fn update_restart_deferred_by_editor(&self) -> bool {
        self.mode != Mode::Normal
            || self.workspace_focus == WorkspaceFocus::Scratchpad
            || self.snippet_modal.is_some()
            || self.command_palette.is_some()
            || self.confirm_end_tmux.is_some()
            || !self.preparing_worktrees.is_empty()
            || self.pending_tmux_launch.is_some()
            || self.github_inspector.as_ref().is_some_and(|inspector| {
                matches!(
                    &inspector.screen,
                    GithubInspectorScreen::NumberPrompt | GithubInspectorScreen::Choose { .. }
                )
            })
    }

    pub fn note_deferred_update_restart(&mut self) {
        self.set_update_notice(
            "Update installed; close the current editor or prompt to restart CST",
        );
    }

    pub fn validate_update_restart_sessions(&mut self) -> bool {
        if !self.update_restart_ready() {
            return false;
        }
        let current = self.running_sessions_for_restart();
        let approved_panes = self
            .restart_after_update
            .as_ref()
            .map(|request| request.panes.as_slice())
            .unwrap_or_default();
        let same_panes = current.panes.len() == approved_panes.len()
            && current
                .panes
                .iter()
                .zip(approved_panes)
                .all(|(current, approved)| {
                    current.pane_id == approved.pane_id
                        && current.copilot_running == approved.copilot_running
                        && current.terminal_generation == approved.terminal_generation
                        && current.session_id == approved.session_id
                });
        if same_panes {
            self.restart_after_update = Some(current);
            return true;
        }
        if current.panes.is_empty() {
            self.restart_after_update = Some(current);
            return true;
        }

        self.restart_after_update = None;
        self.update_restart_requested = false;
        self.confirm_update_restart = true;
        self.cancel_notification_drain();
        self.set_update_notice(
            "Running sessions changed during installation; confirm the updated restart set",
        );
        false
    }

    pub fn recover_update_restart_sessions(&mut self, reason: &str) {
        let Some(request) = self.restart_after_update.clone() else {
            self.cancel_update_restart_after_failure(format!(
                "Update installed, but sessions could not be restarted: {reason}"
            ));
            return;
        };
        let mut recovery_errors = Vec::new();
        for pane in &request.panes {
            if !pane.copilot_running {
                continue;
            }
            let still_running = self
                .mux
                .as_ref()
                .and_then(|mux| mux.pane_for_session(&pane.session_id))
                .and_then(|pane_id| self.mux.as_ref()?.pane(pane_id))
                .is_some_and(|existing| existing.is_running());
            if still_running {
                continue;
            }
            if let Err(error) = self.attach_session(
                &pane.session_id,
                &pane.cwd.to_string_lossy(),
                pane.title.clone(),
            ) {
                recovery_errors.push(format!("'{}': {error}", pane.title));
            }
        }
        if let Some(session_id) = request.focused_session_id.as_deref() {
            if let Some(pane_id) = self
                .mux
                .as_ref()
                .and_then(|mux| mux.pane_for_session(session_id))
            {
                if let Some(mux) = self.mux.as_mut() {
                    mux.focus(pane_id);
                }
                self.view = View::Attached(pane_id);
            }
        }
        if let Some(mux) = self.mux.as_mut() {
            mux.restore_windows(&request.windows);
            crate::mux_input::sync_view(self);
        }
        let message = if recovery_errors.is_empty() {
            format!(
                "Update installed, but restart was cancelled: {reason}. Stopped Copilot sessions \
                 were reopened."
            )
        } else {
            format!(
                "Update installed, but restart and session recovery were incomplete: \
                 {reason}; {}",
                recovery_errors.join("; ")
            )
        };
        self.cancel_update_restart_after_failure(message);
    }

    pub fn retain_terminated_restart_panes(&mut self, terminated: &[crate::mux::PaneId]) {
        let Some(request) = self.restart_after_update.as_mut() else {
            return;
        };
        request.panes.retain(|pane| {
            pane.copilot_running
                && pane
                    .pane_id
                    .is_some_and(|pane_id| terminated.contains(&pane_id))
        });
        if request
            .focused_session_id
            .as_ref()
            .is_some_and(|focused| !request.panes.iter().any(|pane| &pane.session_id == focused))
        {
            request.focused_session_id = request.panes.last().map(|pane| pane.session_id.clone());
        }
    }

    pub fn wait_for_update_install(&mut self) {
        let result = self.update_install_receiver.as_ref().map(|receiver| {
            receiver.recv().unwrap_or_else(|_| {
                Err("background worker stopped before reporting a result".to_string())
            })
        });
        if let Some(result) = result {
            self.apply_update_install_result(result);
        }
    }

    fn begin_update_install(&mut self) {
        let Some(info) = self.update_info.as_ref() else {
            return;
        };
        let version = info.latest_version.clone();
        #[cfg(not(test))]
        {
            self.update_install_receiver =
                Some(crate::updater::install_update_async(version.clone()));
        }
        #[cfg(test)]
        {
            self.update_install_requested_for = Some(version.clone());
        }
        self.set_update_notice(format!(
            "Installing v{version}; CST will restart automatically..."
        ));
    }

    fn poll_update_install(&mut self) {
        let Some(receiver) = self.update_install_receiver.as_ref() else {
            return;
        };
        match receiver.try_recv() {
            Ok(result) => self.apply_update_install_result(result),
            Err(mpsc::TryRecvError::Disconnected) => self.apply_update_install_result(Err(
                "background worker stopped before reporting a result".to_string(),
            )),
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn apply_update_install_result(&mut self, result: UpdateInstallResult) {
        self.update_install_receiver = None;
        match result {
            Ok(UpdateInstallOutcome::Installed(version)) => {
                self.update_info = None;
                self.installed_update_version = Some(version.clone());
                if self.update_restart_requested {
                    self.set_update_notice(format!("Installed v{version}; restarting CST..."));
                } else {
                    self.set_update_notice(format!(
                        "Installed v{version}; restart CST to use the update"
                    ));
                }
            }
            Ok(UpdateInstallOutcome::AlreadyInstalled(version)) => {
                self.update_info = None;
                self.installed_update_version = Some(version.clone());
                if self.update_restart_requested {
                    self.set_update_notice(format!("v{version} is installed; restarting CST..."));
                } else {
                    self.set_update_notice(format!("v{version} is already installed"));
                }
            }
            Err(error) => {
                self.update_restart_requested = false;
                self.restart_after_update = None;
                self.set_update_notice(format!("Update installation failed: {error}"));
            }
        }
    }
}

fn new_mux(config: &UserConfig) -> MuxState {
    // An unparseable prefix falls back to the default rather than refusing to start.
    let prefix = KeyChord::parse(&config.mux_prefix)
        .or_else(|| KeyChord::parse(crate::config::DEFAULT_MUX_PREFIX))
        .expect("the default mux prefix must parse");
    MuxState::new(prefix)
}

fn extract_unique_projects(sessions: &[Session], added: &[String]) -> Vec<String> {
    use chrono::{DateTime, Utc};
    // Track the most recent updated_at per project (using resolved project_root)
    let mut latest: std::collections::HashMap<String, DateTime<Utc>> =
        std::collections::HashMap::new();
    for s in sessions {
        if s.project_root.is_empty() {
            continue;
        }

        if let Some(updated) = s.updated_at {
            let entry = latest.entry(s.project_root.clone()).or_insert(updated);
            if updated > *entry {
                *entry = updated;
            }
        } else {
            latest
                .entry(s.project_root.clone())
                .or_insert_with(|| DateTime::<Utc>::MIN_UTC);
        }
    }
    let mut projects: Vec<String> = latest.keys().cloned().collect();
    projects.sort_by(|a, b| latest[b].cmp(&latest[a])); // most recent first
                                                        // With no sessions there is no activity to rank by, so these follow the ones that
                                                        // have some, newest addition first. A folder deleted since is left out: offering it
                                                        // would only lead to `n` launching Copilot somewhere that does not exist.
    for project in added.iter().rev() {
        let known = projects
            .iter()
            .any(|known| known.eq_ignore_ascii_case(project));
        if !known && std::path::Path::new(project).is_dir() {
            projects.push(project.clone());
        }
    }
    projects
}

/// Without the counts, a refresh that found nothing new looks like one that never ran.
fn refresh_summary(added: usize, removed: usize) -> String {
    match (added, removed) {
        (0, 0) => "Sessions refreshed: none new or deleted".to_string(),
        (added, 0) => format!("Sessions refreshed: {added} new"),
        (0, removed) => format!("Sessions refreshed: {removed} deleted elsewhere"),
        (added, removed) => {
            format!("Sessions refreshed: {added} new, {removed} deleted elsewhere")
        }
    }
}

fn carry_session_details(session: &mut Session, old: Session) {
    session.edited_files = old.edited_files;
    session.last_user_message = old.last_user_message;
    session.turn_count = old.turn_count;
    session.tool_call_count = old.tool_call_count;
    session.details_parsed_len = old.details_parsed_len;
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn app_with(mux: bool) -> App {
        let config = UserConfig {
            mux,
            ..UserConfig::default()
        };
        App::new(Vec::new(), config)
    }

    #[test]
    fn thread_watching_says_when_it_gets_through_again_and_reports_the_next_outage_afresh() {
        // A failure notice left standing reads as though watching had stopped. And an
        // outage tomorrow fails with the same words as one today, so remembering today's
        // would swallow tomorrow's.
        let mut app = app_with(false);
        let outage = "Thread watching will keep retrying: Could not reach GitHub".to_string();

        assert!(app.report_thread_watch_failure(outage.clone()));
        assert!(
            !app.report_thread_watch_failure(outage.clone()),
            "the same failure every retry is noise"
        );

        assert!(app.report_thread_watch_resumed());
        assert_eq!(
            app.status_message.as_deref(),
            Some("Thread watching reached GitHub again")
        );
        assert!(
            !app.report_thread_watch_resumed(),
            "nothing to announce when nothing was said"
        );

        assert!(app.report_thread_watch_failure(outage.clone()));
        assert_eq!(app.status_message.as_deref(), Some(outage.as_str()));
    }

    /// A multiplexed app holding idle sessions `session-1..=count`, recording its
    /// workspace under `root`.
    fn recording_app(count: u64, root: &Path) -> App {
        let mut app = app_with(true);
        app.workspace_record_root = Some(root.to_path_buf());
        for id in 1..=count {
            let (program, args) = if cfg!(windows) {
                (
                    "cmd.exe".to_string(),
                    vec!["/c".to_string(), "ping -n 30 127.0.0.1 >nul".to_string()],
                )
            } else {
                (
                    "/bin/sh".to_string(),
                    vec!["-c".to_string(), "sleep 30".to_string()],
                )
            };
            let events = app.mux.as_ref().unwrap().events.clone();
            let pane = Pane::spawn(
                PaneSpec {
                    id,
                    title: format!("Session {id}"),
                    cwd: std::env::temp_dir(),
                    session_id: format!("session-{id}"),
                    program,
                    args,
                    events_path: None,
                    terminal_light_mode: Some(false),
                    hooks_active: false,
                },
                24,
                80,
                events,
            )
            .unwrap();
            app.mux.as_mut().unwrap().push(pane);
        }
        app
    }

    #[test]
    fn the_workspace_record_follows_the_tabs_and_goes_when_every_tab_closes() {
        let root = tempfile::tempdir().unwrap();
        let mut app = recording_app(3, root.path());
        let mux = app.mux.as_mut().unwrap();
        mux.focus(1);
        mux.split_with(crate::mux::SplitDirection::Columns, 2);
        app.save_workspace_record();

        let files: Vec<_> = std::fs::read_dir(root.path()).unwrap().collect();
        assert_eq!(files.len(), 1, "one record per instance");
        let record: crate::recovery::WorkspaceRecord =
            serde_json::from_slice(&std::fs::read(files[0].as_ref().unwrap().path()).unwrap())
                .unwrap();
        let sessions: Vec<_> = record
            .sessions
            .iter()
            .map(|session| session.session_id.as_str())
            .collect();
        assert_eq!(sessions, ["session-1", "session-2", "session-3"]);
        assert_eq!(record.focused_session_id.as_deref(), Some("session-2"));
        assert_eq!(record.windows.len(), 1, "the tab holding two sessions");
        assert_eq!(record.tab_count(), 2);

        for id in 1..=3 {
            app.mux.as_mut().unwrap().remove(id);
        }
        app.save_workspace_record();
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            0,
            "closing every tab leaves nothing to recover"
        );
    }

    #[test]
    fn only_a_closed_instances_free_sessions_are_offered_and_forgetting_removes_it() {
        let root = tempfile::tempdir().unwrap();
        let mut app = recording_app(1, root.path());
        app.save_workspace_record();
        let now = chrono::Utc::now();
        let closed = crate::recovery::WorkspaceRecord {
            // No process has this id; the instance is gone.
            pid: u32::MAX - 7,
            started_at: now - chrono::Duration::hours(2),
            saved_at: now - chrono::Duration::minutes(10),
            launch_dir: None,
            sessions: ["session-1", "never-started-anywhere"]
                .into_iter()
                .map(|id| crate::recovery::RecordedSession {
                    session_id: id.to_string(),
                    cwd: ".".to_string(),
                    title: id.to_string(),
                })
                .collect(),
            focused_session_id: None,
            windows: Vec::new(),
        };
        crate::recovery::write_in(root.path(), &closed).unwrap();

        app.refresh_recoverable();
        assert_eq!(app.recoverable.len(), 1, "not this instance's own record");
        let offered: Vec<_> = app.recoverable[0]
            .sessions
            .iter()
            .map(|session| session.session_id.as_str())
            .collect();
        assert_eq!(
            offered,
            ["never-started-anywhere"],
            "a session already open here is not resumed again"
        );

        app.forget_workspace(0);
        assert!(app.recoverable.is_empty());
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            1,
            "only ours"
        );
        let _ = app.mux.as_mut().unwrap().shutdown();
    }

    #[test]
    fn cli_override_is_not_persisted_by_settings() {
        // Simulates `--mux` on a machine whose config file says mux is off.
        let mut app = app_with(true);
        app.mux_on_disk = false;

        assert!(app.mux_enabled());
        assert!(!app.persistable_config().mux);
    }

    #[test]
    fn turning_the_multiplexer_on_beats_a_command_line_flag_so_it_still_works_after_an_update() {
        // An update restart relaunches a launcher-mode CST with `--no-mux`, every time.
        let mut app = app_with(false);
        app.mux_on_disk = false;

        app.set_mux_setting(!app.mux_on_disk);

        assert!(
            app.config.mux,
            "the main loop brings the multiplexer up from this"
        );
        assert!(app.persistable_config().mux);
    }

    #[test]
    fn stopping_the_multiplexer_forgets_panels_a_later_pane_could_inherit_by_its_number() {
        let mut app = app_with(true);
        app.scratchpad_open.insert(1);
        app.terminal_open.insert(1);

        app.stop_mux();
        app.start_mux();

        assert!(app.scratchpad_open.is_empty());
        assert!(app.terminal_open.is_empty());
    }

    #[test]
    fn settings_toggle_is_persisted() {
        let mut app = app_with(false);
        app.mux_on_disk = true;
        assert!(app.persistable_config().mux);
    }

    #[test]
    fn project_snippet_save_uses_the_project_config_without_touching_global_config() {
        let project = tempfile::tempdir().unwrap();
        let mut app = app_with(false);
        let snippet = crate::config::PromptSnippet {
            name: "Repository review".to_string(),
            prompt: "Review this repository.".to_string(),
        };

        app.persist_snippets(&SnippetUpdate {
            global: Vec::new(),
            project: vec![snippet.clone()],
            original_global: Vec::new(),
            original_project: Vec::new(),
            project_root: Some(project.path().to_path_buf()),
            global_dirty: false,
            project_dirty: true,
        })
        .unwrap();

        assert!(app.config.snippets.is_empty());
        let settings = ProjectSettings::load(project.path(), &app.config).unwrap();
        assert_eq!(settings.snippets(), &[snippet]);
    }

    #[test]
    fn project_snippet_save_refuses_to_overwrite_an_external_change() {
        let project = tempfile::tempdir().unwrap();
        let original = crate::config::PromptSnippet {
            name: "Original".to_string(),
            prompt: "original".to_string(),
        };
        let external = crate::config::PromptSnippet {
            name: "External".to_string(),
            prompt: "changed elsewhere".to_string(),
        };
        let mut settings = ProjectSettings::load(project.path(), &UserConfig::default()).unwrap();
        settings.set_snippets(vec![external.clone()]);
        settings.save().unwrap();
        let mut app = app_with(false);

        let error = app
            .persist_snippets(&SnippetUpdate {
                global: Vec::new(),
                project: vec![crate::config::PromptSnippet {
                    name: "Mine".to_string(),
                    prompt: "my edit".to_string(),
                }],
                original_global: Vec::new(),
                original_project: vec![original],
                project_root: Some(project.path().to_path_buf()),
                global_dirty: false,
                project_dirty: true,
            })
            .unwrap_err()
            .to_string();

        assert!(error.contains("changed on disk"));
        let reloaded = ProjectSettings::load(project.path(), &app.config).unwrap();
        assert_eq!(reloaded.snippets(), &[external]);
    }

    #[test]
    fn adopting_fresh_global_config_keeps_runtime_mux_override() {
        let mut app = app_with(true);
        app.mux_on_disk = false;
        app.adopt_persisted_config(UserConfig {
            mux: false,
            model: Some("fresh-model".to_string()),
            snippets: vec![crate::config::PromptSnippet {
                name: "Fresh".to_string(),
                prompt: "fresh prompt".to_string(),
            }],
            ..UserConfig::default()
        });

        assert!(app.config.mux, "the live CLI override remains active");
        assert!(!app.mux_on_disk, "future saves retain the disk value");
        assert_eq!(app.config.model.as_deref(), Some("fresh-model"));
        assert_eq!(app.config.snippets[0].name, "Fresh");
    }

    #[test]
    fn live_reload_adopts_notification_changes_and_runtime_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                mux: false,
                mux_prefix: "C-a".to_string(),
                theme: ThemeName::SolarizedLight,
                notifications: crate::config::NotificationConfig {
                    enabled: true,
                    server: "https://ntfy.example.test".to_string(),
                    topic: "new_topic".to_string(),
                    ..Default::default()
                },
                ntfy_access_token: "tk_new_token".to_string(),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut app = app_with(true);
        app.mux_on_disk = true;
        app.set_global_config_path(path.clone());

        assert!(app.request_config_reload());

        assert!(
            app.config.mux,
            "another instance turning it off does not rearrange this one"
        );
        assert!(!app.mux_on_disk);
        assert_eq!(
            app.mux.as_ref().unwrap().prefix.label(),
            "C-a",
            "safe runtime settings update immediately"
        );
        assert_eq!(app.config.notifications.server, "https://ntfy.example.test");
        assert_eq!(app.config.ntfy_access_token, "tk_new_token");
        assert_eq!(app.theme_name(), ThemeName::SolarizedLight);
    }

    #[test]
    fn live_reload_waits_until_the_settings_modal_closes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                model: Some("new-model".to_string()),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut app = app_with(false);
        app.set_global_config_path(path);
        app.mode = Mode::Settings;
        app.settings_input = "unsaved text".to_string();

        assert!(!app.request_config_reload());
        assert_eq!(app.settings_input, "unsaved text");
        assert!(app.config.model.is_none());

        app.mode = Mode::Normal;
        assert!(app.poll_config_reload());
        assert_eq!(app.config.model.as_deref(), Some("new-model"));
    }

    #[test]
    fn opening_settings_loads_the_revision_used_as_its_save_baseline() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                model: Some("external".to_string()),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut app = app_with(false);
        app.config.model = Some("stale".to_string());
        app.set_global_config_path(path);

        app.begin_global_settings();

        assert_eq!(app.config.model.as_deref(), Some("external"));
        assert!(app.settings_config_revision.is_some());
    }

    #[test]
    fn invalid_config_cannot_be_overwritten_from_the_settings_modal() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(&path, "{invalid").unwrap();
        let mut app = app_with(false);
        app.set_global_config_path(path.clone());

        app.begin_global_settings();
        let error = app.save_global_settings().unwrap_err().to_string();

        assert!(error.contains("Invalid global settings"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "{invalid");
    }

    #[test]
    fn invalid_reloaded_prefix_keeps_the_working_runtime_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                mux: true,
                mux_prefix: "not-a-chord".to_string(),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut app = app_with(true);
        app.set_global_config_path(path);

        assert!(app.request_config_reload());

        assert_eq!(app.mux.as_ref().unwrap().prefix.label(), "C-b");
        assert_eq!(app.config.mux_prefix, "C-b");
        assert!(app
            .status_message
            .as_deref()
            .unwrap()
            .contains("invalid mux prefix"));
    }

    #[test]
    fn invalid_external_config_keeps_the_last_known_good_runtime_values() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(&path, "{invalid").unwrap();
        let mut app = app_with(false);
        app.config.model = Some("known-good".to_string());
        app.set_global_config_path(path.clone());

        assert!(app.request_config_reload());

        assert_eq!(app.config.model.as_deref(), Some("known-good"));
        assert!(app
            .status_message
            .as_deref()
            .unwrap()
            .contains("Cannot reload global settings"));
        let save_error = app.save_config().unwrap_err().to_string();
        assert!(save_error.contains("no valid loaded revision"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "{invalid");
    }

    #[test]
    fn unknown_external_theme_keeps_the_last_known_good_theme() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                theme: ThemeName::Nord,
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut app = app_with(false);
        app.set_global_config_path(path.clone());
        assert!(app.request_config_reload());
        assert_eq!(app.theme_name(), ThemeName::Nord);

        std::fs::write(&path, r#"{"theme":"unknown-theme"}"#).unwrap();
        assert!(app.request_config_reload());

        assert_eq!(app.theme_name(), ThemeName::Nord);
        assert!(app
            .status_message
            .as_deref()
            .unwrap()
            .contains("Cannot reload global settings"));
    }

    #[test]
    fn temporarily_missing_config_keeps_the_last_known_good_runtime_values() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                model: Some("known-good".to_string()),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut app = app_with(false);
        app.set_global_config_path(path.clone());
        assert!(app.request_config_reload());
        std::fs::remove_file(path).unwrap();

        assert!(!app.request_config_reload());
        assert_eq!(app.config.model.as_deref(), Some("known-good"));
        assert!(app.config_reload_pending);
    }

    #[test]
    fn first_run_missing_config_can_be_created_from_explicit_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        let mut app = app_with(false);
        app.set_global_config_path(path.clone());
        assert!(!app.request_config_reload());
        app.config.model = Some("first-save".to_string());

        app.save_config().unwrap();

        let saved: UserConfig =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(saved.model.as_deref(), Some("first-save"));
    }

    #[test]
    fn external_favorite_changes_resort_without_losing_selection() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                favorites: vec!["beta".to_string()],
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut app = App::new(
            vec![
                session("alpha", "project", "2026-08-21T10:00:00Z"),
                session("beta", "project", "2026-08-20T10:00:00Z"),
            ],
            UserConfig::default(),
        );
        app.focus_session("alpha");
        app.set_global_config_path(path);

        assert!(app.request_config_reload());

        assert_eq!(visible_ids(&app), vec!["beta", "alpha"]);
        assert_eq!(app.selected_session().unwrap().id, "alpha");
    }

    #[test]
    fn live_reload_refreshes_open_project_settings_global_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                worktree: crate::config::WorktreeConfig {
                    branch_prefix: "fresh/".to_string(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut app = app_with(false);
        app.project_settings = Some(ProjectSettings::load(project.path(), &app.config).unwrap());
        app.mode = Mode::ProjectSettings;
        app.set_global_config_path(path);

        assert!(app.request_config_reload());

        assert_eq!(
            app.project_settings
                .as_ref()
                .unwrap()
                .effective_branch_prefix(),
            "fresh/"
        );
    }

    #[test]
    fn redirected_config_reads_and_writes_the_same_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        let mut app = app_with(false);
        app.set_global_config_path(path.clone());
        app.begin_global_settings();
        app.config.model = Some("saved-model".to_string());

        app.save_global_settings().unwrap();

        let saved: UserConfig =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(saved.model.as_deref(), Some("saved-model"));
    }

    #[test]
    fn settings_save_refuses_to_overwrite_another_instances_change() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                model: Some("initial".to_string()),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut app = app_with(false);
        app.set_global_config_path(path.clone());
        app.begin_global_settings();
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                model: Some("external".to_string()),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        app.config.model = Some("mine".to_string());

        let error = app.save_global_settings().unwrap_err().to_string();

        assert!(error.contains("changed in another instance"));
        assert_eq!(app.config.model.as_deref(), Some("external"));
        let saved: UserConfig =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(saved.model.as_deref(), Some("external"));
    }

    #[test]
    fn theme_save_conflict_keeps_the_theme_reloaded_from_another_instance() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(&path, serde_json::to_vec(&UserConfig::default()).unwrap()).unwrap();
        let mut app = app_with(false);
        app.set_global_config_path(path.clone());
        app.begin_global_settings();
        app.open_theme_picker();
        app.theme_picker.as_mut().unwrap().selected = ThemeName::ALL
            .iter()
            .position(|name| *name == ThemeName::Gruvbox)
            .unwrap();
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                theme: ThemeName::Nord,
                model: Some("external".to_string()),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();

        assert!(app.confirm_theme_picker().is_err());

        assert_eq!(app.config.theme, ThemeName::Nord);
        assert_eq!(app.config.model.as_deref(), Some("external"));
        assert_eq!(app.theme_picker.unwrap().original, ThemeName::Nord);
        assert_eq!(app.theme_name(), ThemeName::Gruvbox);
        app.cancel_theme_picker();
        assert_eq!(app.theme_name(), ThemeName::Nord);
    }

    #[test]
    fn settings_save_updates_its_revision_before_the_watcher_echoes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(&path, serde_json::to_vec(&UserConfig::default()).unwrap()).unwrap();
        let mut app = app_with(false);
        app.set_global_config_path(path);
        app.begin_global_settings();
        app.config.model = Some("mine".to_string());

        app.save_global_settings().unwrap();

        assert!(
            !app.request_config_reload(),
            "the watcher echo for this instance's own save must not look external"
        );
        assert!(!app.config_reload_pending);
    }

    #[test]
    fn notification_enqueue_refreshes_external_routing_without_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&UserConfig {
                notifications: crate::config::NotificationConfig {
                    enabled: true,
                    server: "https://ntfy.example.test".to_string(),
                    topic: "fresh_topic".to_string(),
                    ..Default::default()
                },
                ntfy_access_token: "tk_fresh_token".to_string(),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut app = app_with(false);
        app.set_global_config_path(path);

        app.enqueue_notification(NotificationKind::Ready, "Fresh route".to_string(), None);

        assert_eq!(app.notification_requests.len(), 1);
        assert_eq!(
            app.notification_requests[0].config.server,
            "https://ntfy.example.test"
        );
        assert_eq!(app.notification_requests[0].config.topic, "fresh_topic");
        assert_eq!(app.notification_requests[0].access_token, "tk_fresh_token");
    }

    #[test]
    fn notification_enqueue_honors_external_revocation_while_settings_are_open() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        std::fs::write(&path, serde_json::to_vec(&UserConfig::default()).unwrap()).unwrap();
        let mut app = app_with(false);
        app.set_global_config_path(path);
        app.config.notifications.enabled = true;
        app.config.notifications.topic = "stale_topic".to_string();
        app.mode = Mode::Settings;

        app.enqueue_notification(NotificationKind::Ready, "Revoked".to_string(), None);

        assert!(
            app.notification_requests.is_empty(),
            "the current disk snapshot disabled notifications"
        );
    }

    fn telegram_paired_app() -> App {
        let mut app = app_with(false);
        // Otherwise enqueueing reloads the config from disk, which in a test is the
        // user's real file.
        app.disable_config_persistence();
        app.config.telegram.enabled = true;
        app.config.telegram.chat_id = Some(-100);
        app.config.telegram.user_id = Some(7);
        app.config.telegram.chat_mode = crate::config::TelegramChatMode::Forum;
        app.config.telegram_bot_token =
            "123456:AAHsecretsecretsecretsecretsecretsecret".to_string();
        app
    }

    #[test]
    fn a_telegram_notification_goes_out_whether_or_not_ntfy_is_configured() {
        use crate::telegram::worker::OutboundJob;

        let mut app = telegram_paired_app();
        app.config.notifications.enabled = false;

        app.enqueue_notification(
            NotificationKind::Ready,
            "Plan review".to_string(),
            Some("sid-1"),
        );

        assert!(app.notification_requests.is_empty(), "ntfy is off");
        assert_eq!(app.telegram_outbound.len(), 1);
        let outbound = &app.telegram_outbound[0];
        assert_eq!(outbound.chat_id, -100);
        assert_eq!(outbound.mode, crate::config::TelegramChatMode::Forum);
        assert_eq!(
            outbound.token,
            "123456:AAHsecretsecretsecretsecretsecretsecret"
        );
        match &outbound.job {
            OutboundJob::Notify {
                session_id,
                content,
            } => {
                assert_eq!(session_id, "sid-1");
                assert_eq!(content.title, "Plan review");
                assert_eq!(content.kind, NotificationKind::Ready);
                assert!(content.body.is_none(), "no event log, so no last message");
            }
            other => panic!("expected a notification, got {other:?}"),
        }
    }

    #[test]
    fn telegram_sends_nothing_while_off_unpaired_or_without_a_session() {
        let mut app = telegram_paired_app();
        app.config.telegram.chat_id = None;
        app.enqueue_notification(NotificationKind::Ready, "Unpaired".to_string(), Some("sid"));
        assert!(
            app.telegram_outbound.is_empty(),
            "enabled but unpaired has nowhere to send"
        );

        let mut app = telegram_paired_app();
        app.config.telegram.enabled = false;
        app.enqueue_notification(NotificationKind::Ready, "Off".to_string(), Some("sid"));
        assert!(app.telegram_outbound.is_empty());

        let mut app = telegram_paired_app();
        app.enqueue_notification(NotificationKind::Ready, "No session".to_string(), None);
        assert!(
            app.telegram_outbound.is_empty(),
            "a reply would have nowhere to route"
        );

        assert!(app.telegram_poll_settings().is_some());
        app.config.telegram.enabled = false;
        assert!(
            app.telegram_poll_settings().is_none(),
            "no poller while off"
        );
    }

    #[test]
    fn arming_a_pairing_code_writes_it_for_the_poller_and_the_answer_lands_in_the_settings() {
        use crate::telegram::store::{self, Pairing};
        use crate::telegram::wizard::{Outcome, StepKind, StepState};

        let temp = tempfile::tempdir().unwrap();
        let mut app = app_with(false);
        app.telegram_state_root = temp.path().to_path_buf();
        app.config.telegram_bot_token =
            "123456:AAHsecretsecretsecretsecretsecretsecret".to_string();
        app.open_telegram_wizard();
        app.telegram_wizard
            .as_mut()
            .unwrap()
            .apply(Outcome::Identity {
                id: 1,
                username: "cst_bot".to_string(),
            });
        // Move to the Pair row and press Enter.
        app.telegram_wizard.as_mut().unwrap().cursor = 2;
        app.telegram_wizard_enter();

        let state = store::load_in(temp.path());
        let Some(Pairing::Armed { code, .. }) = state.pairing else {
            panic!("the code should be on disk for whichever CST polls: {state:?}");
        };
        assert_eq!(code.len(), 6);
        assert!(app.telegram_wizard.as_ref().unwrap().pairing.is_some());
        assert!(
            !app.config.telegram.enabled && !app.config.telegram_bot_token.is_empty(),
            "a checked token is kept, but only a completed pairing turns the channel on"
        );
        assert!(
            app.telegram_poll_settings().is_some(),
            "the poll loop runs while a code is armed, or nobody would see it arrive"
        );

        // The poller (in some CST) records who sent it.
        store::update_in(temp.path(), |state| {
            state.pairing = Some(Pairing::Paired(crate::telegram::Paired {
                chat_id: -42,
                user_id: 7,
                mode: crate::config::TelegramChatMode::Forum,
            }));
        })
        .unwrap();

        assert!(
            app.flush_telegram_replies(),
            "the changed file is noticed on the tick"
        );
        assert!(
            app.config.telegram.enabled,
            "paired now, so the channel is on"
        );
        assert_eq!(app.config.telegram.chat_id, Some(-42));
        assert_eq!(app.config.telegram.user_id, Some(7));
        assert_eq!(
            app.config.telegram.chat_mode,
            crate::config::TelegramChatMode::Forum
        );
        let wizard = app.telegram_wizard.as_ref().unwrap();
        assert!(matches!(
            wizard.state_of(StepKind::Pair),
            Some(StepState::Done(_))
        ));
        assert!(wizard.pairing.is_none());

        // Closing with a code still armed would leave it for a stranger to find later.
        // Pressing Enter on the Pair row again arms a fresh one, as re-pairing does.
        app.telegram_wizard.as_mut().unwrap().cursor = 2;
        app.telegram_wizard_enter();
        assert!(matches!(
            store::load_in(temp.path()).pairing,
            Some(Pairing::Armed { .. })
        ));
        app.close_telegram_wizard();
        assert!(store::load_in(temp.path()).pairing.is_none());
        assert!(app.telegram_wizard.is_none());
    }

    #[test]
    fn a_reply_for_a_session_that_is_not_open_is_refused_at_once_and_dropped() {
        use crate::telegram::store::{self, Reply, ReplyStatus};
        use crate::telegram::worker::OutboundJob;

        let temp = tempfile::tempdir().unwrap();
        let mut app = telegram_paired_app();
        app.telegram_state_root = temp.path().to_path_buf();
        let mut closed = session("sid-closed", "proj", "2026-01-01T10:00:00Z");
        closed.summary = Some("Closed one".to_string());
        app.sessions.push(closed);
        store::update_in(temp.path(), |state| {
            state.record_reply(Reply {
                update_id: 1,
                user_message_id: 10,
                session_id: "sid-closed".to_string(),
                text: "go".to_string(),
                tool_call_id: None,
                received_at: chrono::Utc::now(),
                planned_at: chrono::Utc::now(),
                queued_told: false,
                answering: false,
                queued_message_id: None,
                presses_escape: false,
                holds_for_idle: false,
                status: ReplyStatus::Planned,
            });
            state.record_reply(Reply {
                update_id: 2,
                user_message_id: 20,
                session_id: "sid-gone".to_string(),
                text: "anyone?".to_string(),
                tool_call_id: None,
                received_at: chrono::Utc::now(),
                planned_at: chrono::Utc::now(),
                queued_told: false,
                answering: false,
                queued_message_id: None,
                presses_escape: false,
                holds_for_idle: false,
                status: ReplyStatus::Planned,
            });
        })
        .unwrap();

        assert!(app.flush_telegram_replies());

        assert!(
            store::load_in(temp.path()).replies.is_empty(),
            "nothing is held"
        );
        let said: Vec<(Option<i64>, String)> = app
            .telegram_outbound
            .iter()
            .filter_map(|outbound| match &outbound.job {
                OutboundJob::Say { reply_to, text, .. } => Some((*reply_to, text.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(said
            .iter()
            .any(|(to, text)| *to == Some(10) && text.contains("Closed one is not open in CST")));
        assert!(said
            .iter()
            .any(|(to, text)| *to == Some(20) && text.contains("no longer exists")));
    }

    #[test]
    fn pane_list_reports_when_there_is_nothing_to_switch_to() {
        let mut app = app_with(true);
        app.open_pane_list();
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.status_message.is_some());
    }

    #[test]
    fn pane_list_is_inert_without_the_multiplexer() {
        let mut app = app_with(false);
        app.open_pane_list();
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.status_message.is_none());
    }

    #[test]
    fn panel_preferences_restore_for_a_new_pane_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let session_id = "workspace-restart-session";

        let mut first_run = app_with(true);
        first_run.set_workspace_state_root(temp.path().to_path_buf());
        first_run.remember_scratchpad_panel(1, session_id, true);
        first_run.remember_terminal_panel(1, session_id, true);

        let mut restarted = app_with(true);
        restarted.set_workspace_state_root(temp.path().to_path_buf());
        restarted.restore_workspace_panels(42, session_id);

        assert!(restarted.scratchpad_open.contains(&42));
        assert!(restarted.terminal_open.contains(&42));
        assert!(!restarted.scratchpad_open.contains(&1));
        assert!(!restarted.terminal_open.contains(&1));
    }

    #[test]
    fn stopped_attached_terminal_collapses_and_clears_persisted_open_state() {
        let directory = tempfile::tempdir().unwrap();
        let state_root = directory.path().join("state");
        let session_id = "terminal-exit-session";
        let mut app = app_with(true);
        app.set_workspace_state_root(state_root.clone());

        let (program, args) = if cfg!(windows) {
            (
                "cmd.exe".to_string(),
                vec!["/c".to_string(), "ping -n 30 127.0.0.1 >nul".to_string()],
            )
        } else {
            (
                "/bin/sh".to_string(),
                vec!["-c".to_string(), "sleep 30".to_string()],
            )
        };
        let events = app.mux.as_ref().unwrap().events.clone();
        let pane = crate::mux::Pane::spawn(
            crate::mux::PaneSpec {
                id: 42,
                title: "Session".to_string(),
                cwd: directory.path().to_path_buf(),
                session_id: session_id.to_string(),
                program,
                args,
                events_path: None,
                terminal_light_mode: Some(false),
                hooks_active: false,
            },
            24,
            80,
            events,
        )
        .unwrap();
        app.mux.as_mut().unwrap().push(pane);
        app.view = View::Attached(42);

        app.terminal
            .activate(
                session_id.to_string(),
                "Terminal".to_string(),
                directory.path().to_string_lossy().to_string(),
                &app.config.terminal,
            )
            .unwrap();
        app.terminal_owner = Some(42);
        app.remember_terminal_panel(42, session_id, true);
        app.workspace_focus = WorkspaceFocus::Terminal;
        app.terminal.exit_active_for_test().unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline && app.terminal.stopped_session_ids().is_empty()
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        app.collapse_stopped_terminals();

        assert!(!app.terminal.is_visible());
        assert_eq!(app.terminal_owner, None);
        assert!(!app.terminal_open.contains(&42));
        assert_eq!(app.workspace_focus, WorkspaceFocus::Chat);
        assert!(
            !crate::workspace_state::load_in(&state_root, session_id)
                .unwrap()
                .terminal_open
        );
        assert_eq!(
            app.terminal
                .activate(
                    session_id.to_string(),
                    "Terminal".to_string(),
                    directory.path().to_string_lossy().to_string(),
                    &app.config.terminal,
                )
                .unwrap(),
            crate::terminal_pane::Activation::Restarted
        );

        let _ = app.terminal.shutdown();
        let _ = app.mux.as_mut().unwrap().shutdown();
    }

    fn session(id: &str, project: &str, updated_at: &str) -> Session {
        Session {
            id: id.to_string(),
            cwd: project.to_string(),
            project_root: project.to_string(),
            summary: Some(format!("Session {id}")),
            created_at: None,
            updated_at: Some(
                DateTime::parse_from_rfc3339(updated_at)
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            is_active: false,
            dir_path: PathBuf::from(id),
            edited_files: Vec::new(),
            last_user_message: None,
            turn_count: 0,
            tool_call_count: 0,
            details_parsed_len: 0,
        }
    }

    fn visible_ids(app: &App) -> Vec<&str> {
        app.filtered_indices
            .iter()
            .map(|&index| app.sessions[index].id.as_str())
            .collect()
    }

    #[test]
    fn refreshing_sessions_adds_new_metadata_without_losing_cached_details_or_selection() {
        let mut existing = session("existing", "project-a", "2026-08-21T10:00:00Z");
        existing.edited_files = vec!["src/main.rs".to_string()];
        existing.last_user_message = Some("keep me".to_string());
        existing.turn_count = 7;
        existing.tool_call_count = 11;
        existing.details_parsed_len = 1234;
        let mut app = App::new(vec![existing], UserConfig::default());

        let renamed = Session {
            summary: Some("Current persisted name".to_string()),
            ..session("existing", "project-a", "2026-08-21T11:00:00Z")
        };
        let new = Session {
            summary: Some("Brand new session".to_string()),
            ..session("new", "project-b", "2026-08-21T12:00:00Z")
        };
        app.merge_session_metadata(vec![renamed, new]);

        assert_eq!(app.selected_session().unwrap().id, "existing");
        let existing = app
            .sessions
            .iter()
            .find(|session| session.id == "existing")
            .unwrap();
        assert_eq!(existing.display_name(), "Current persisted name");
        assert_eq!(existing.edited_files, ["src/main.rs"]);
        assert_eq!(existing.last_user_message.as_deref(), Some("keep me"));
        assert_eq!(existing.turn_count, 7);
        assert_eq!(existing.tool_call_count, 11);
        assert_eq!(existing.details_parsed_len, 1234);
        assert!(app.sessions.iter().any(|session| session.id == "new"));
        assert!(app
            .unique_projects
            .iter()
            .any(|project| project == "project-b"));
    }

    #[test]
    fn tmux_refresh_is_skipped_entirely_where_tmux_cannot_work() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.tmux_support = TmuxSupport::Unavailable("not here".to_string());

        assert!(!app.refresh_tmux_sessions());
        assert!(
            app.status_message.is_none(),
            "an impossible feature must not produce periodic errors"
        );
    }

    #[test]
    fn externally_launched_tmux_session_is_added_and_selected_when_metadata_appears() {
        let home = tempfile::tempdir().unwrap();
        let session_dir = home.path().join("session-state").join("external-session");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join("workspace.yaml"),
            format!(
                "id: external-session\ncwd: {}\nname: External tmux session\n",
                home.path().display()
            ),
        )
        .unwrap();

        let mut app = App::new(Vec::new(), UserConfig::default());
        app.copilot_home = home.path().to_path_buf();
        app.track_external_session("external-session".to_string());
        app.poll_external_sessions();

        assert!(app.pending_external_sessions.is_empty());
        assert_eq!(app.selected_session().unwrap().id, "external-session");
        assert_eq!(
            app.selected_session().unwrap().display_name(),
            "External tmux session"
        );
    }

    #[test]
    fn a_slow_tmux_launch_does_not_steal_a_selection_the_user_has_since_moved() {
        let home = tempfile::tempdir().unwrap();
        let session_dir = home.path().join("session-state").join("external-session");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join("workspace.yaml"),
            format!(
                "id: external-session\ncwd: {}\nname: External tmux session\n",
                home.path().display()
            ),
        )
        .unwrap();

        let mut app = App::new(
            vec![
                session("first-session", "project-a", "2026-08-21T12:00:00Z"),
                session("other-session", "project-b", "2026-08-21T13:00:00Z"),
            ],
            UserConfig::default(),
        );
        app.copilot_home = home.path().to_path_buf();
        app.focus_session("first-session");
        app.track_external_session("external-session".to_string());
        // Copilot can take many seconds to write its metadata; meanwhile the user
        // selects something else.
        app.focus_session("other-session");

        app.poll_external_sessions();

        assert!(app.pending_external_sessions.is_empty());
        assert_eq!(
            app.selected_session().unwrap().id,
            "other-session",
            "the user's selection must survive the late metadata arrival"
        );
        assert!(
            app.sessions
                .iter()
                .any(|session| session.id == "external-session"),
            "the new session is still merged into the list"
        );
    }

    #[test]
    fn pane_switcher_prefers_the_refreshed_session_name_to_an_old_window_title() {
        let persisted = Session {
            summary: Some("EmbViz".to_string()),
            ..session("new-session", "project", "2026-08-21T12:00:00Z")
        };
        let app = App::new(vec![persisted], UserConfig::default());

        assert_eq!(
            app.pane_session_title(
                "new-session",
                "Create Embedding Space Visualizations - GitHub Copilot"
            ),
            "EmbViz"
        );
        assert_eq!(
            app.pane_session_title("not-on-disk-yet", "Starting Copilot"),
            "Starting Copilot"
        );
    }

    #[test]
    fn a_session_created_after_startup_is_discovered_from_disk() {
        let home = tempfile::tempdir().unwrap();
        let session_dir = home.path().join("session-state").join("fresh-session");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join("workspace.yaml"),
            format!(
                "id: fresh-session\ncwd: {}\nname: Fresh name\n\
                 created_at: 2026-08-21T12:00:00Z\nupdated_at: 2026-08-21T12:00:01Z\n",
                home.path().display()
            ),
        )
        .unwrap();

        let mut app = App::new(Vec::new(), UserConfig::default());
        app.copilot_home = home.path().to_path_buf();
        let fresh = crate::session::loader::load_session(&app.copilot_home, "fresh-session")
            .unwrap()
            .expect("new session metadata");
        app.merge_session_metadata(vec![fresh]);

        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].id, "fresh-session");
        assert_eq!(app.sessions[0].display_name(), "Fresh name");
    }

    #[test]
    fn background_catalog_completion_keeps_selection_details_and_concurrent_sessions() {
        let mut favorite = session("favorite", "project-a", "2026-08-21T10:00:00Z");
        favorite.summary = Some("Current favorite name".to_string());
        favorite.turn_count = 9;
        favorite.details_parsed_len = 456;
        let concurrent = session("created-during-scan", "project-c", "2026-08-21T12:30:00Z");
        let mut app = App::new(vec![favorite, concurrent], UserConfig::default());
        app.focus_session("favorite");

        let loaded_favorite = Session {
            summary: Some("Stale worker name".to_string()),
            ..session("favorite", "project-a", "2026-08-21T12:00:00Z")
        };
        let temp = tempfile::tempdir().unwrap();
        let historical_dir = temp.path().join("historical");
        std::fs::create_dir(&historical_dir).unwrap();
        std::fs::write(historical_dir.join("workspace.yaml"), "id: historical\n").unwrap();
        let historical = Session {
            dir_path: historical_dir,
            ..session("historical", "project-b", "2026-08-20T12:00:00Z")
        };
        let (sender, receiver) = mpsc::channel();
        app.begin_session_load(receiver);
        assert!(app.sessions_loading());
        sender.send(Ok(vec![loaded_favorite, historical])).unwrap();

        app.poll_session_load();

        assert!(!app.sessions_loading());
        assert_eq!(app.selected_session().unwrap().id, "favorite");
        let favorite = app
            .sessions
            .iter()
            .find(|session| session.id == "favorite")
            .unwrap();
        assert_eq!(favorite.display_name(), "Current favorite name");
        assert_eq!(favorite.turn_count, 9);
        assert_eq!(favorite.details_parsed_len, 456);
        assert!(app
            .sessions
            .iter()
            .any(|session| session.id == "historical"));
        assert!(
            app.sessions
                .iter()
                .any(|session| session.id == "created-during-scan"),
            "a session created after the worker's directory snapshot must survive"
        );
    }

    #[test]
    fn background_catalog_does_not_resurrect_deleted_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let deleted = Session {
            dir_path: temp.path().join("already-deleted"),
            ..session("deleted", "project", "2026-08-21T12:00:00Z")
        };
        let mut app = App::new(Vec::new(), UserConfig::default());

        app.apply_loaded_catalog(vec![deleted]);

        assert!(app.sessions.is_empty());
    }

    /// A session whose folder exists, which is what a refresh checks before keeping it.
    fn session_on_disk(root: &Path, id: &str, updated_at: &str) -> Session {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("workspace.yaml"), format!("id: {id}\n")).unwrap();
        Session {
            dir_path: dir,
            ..session(id, "project", updated_at)
        }
    }

    fn ids(app: &App) -> Vec<&str> {
        let mut ids: Vec<&str> = app
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn a_refresh_shows_what_changed_elsewhere_while_keeping_the_selection_and_its_details() {
        let temp = tempfile::tempdir().unwrap();
        let mut kept = session_on_disk(temp.path(), "kept", "2026-08-21T10:00:00Z");
        kept.summary = Some("Name when CST started".to_string());
        kept.turn_count = 5;
        kept.details_parsed_len = 789;
        // Its folder is gone: deleted from another CST, or by hand.
        let deleted = session("deleted-elsewhere", "project", "2026-08-21T11:00:00Z");
        let mut app = App::new(vec![kept, deleted], UserConfig::default());
        app.focus_session("kept");

        let (sender, receiver) = mpsc::channel();
        app.begin_session_refresh(receiver, true);
        let renamed = Session {
            summary: Some("Renamed in another CST".to_string()),
            ..session_on_disk(temp.path(), "kept", "2026-08-21T12:00:00Z")
        };
        let started = session_on_disk(temp.path(), "started-elsewhere", "2026-08-21T09:00:00Z");
        sender.send(Ok(vec![renamed, started])).unwrap();

        assert!(app.poll_session_load(), "a finished scan must repaint");
        assert_eq!(ids(&app), ["kept", "started-elsewhere"]);
        let kept = app.selected_session().unwrap();
        assert_eq!(kept.id, "kept");
        assert_eq!(kept.display_name(), "Renamed in another CST");
        assert_eq!(kept.turn_count, 5);
        assert_eq!(kept.details_parsed_len, 789);
        assert_eq!(
            app.status_message.as_deref(),
            Some("Sessions refreshed: 1 new, 1 deleted elsewhere")
        );
    }

    #[test]
    fn a_refresh_does_not_undo_a_rename_made_while_it_ran_or_drop_a_session_it_missed() {
        let temp = tempfile::tempdir().unwrap();
        let renamed = session_on_disk(temp.path(), "renamed-here", "2026-08-21T10:00:00Z");
        // Being rewritten when the worker read it, so it failed to parse and is absent
        // from the scan, although it is still on disk.
        let missed = session_on_disk(temp.path(), "mid-rewrite", "2026-08-21T11:00:00Z");
        let mut app = App::new(vec![renamed, missed], UserConfig::default());

        let (sender, receiver) = mpsc::channel();
        app.begin_session_refresh(receiver, true);
        let index = app
            .sessions
            .iter()
            .position(|session| session.id == "renamed-here")
            .unwrap();
        app.sessions[index].summary = Some("Renamed while scanning".to_string());
        app.note_session_changed("renamed-here");
        let read_before_the_rename = Session {
            summary: Some("Name before the rename".to_string()),
            ..session_on_disk(temp.path(), "renamed-here", "2026-08-21T10:00:00Z")
        };
        sender.send(Ok(vec![read_before_the_rename])).unwrap();
        app.poll_session_load();

        assert_eq!(ids(&app), ["mid-rewrite", "renamed-here"]);
        let renamed = app
            .sessions
            .iter()
            .find(|session| session.id == "renamed-here")
            .unwrap();
        assert_eq!(renamed.display_name(), "Renamed while scanning");
        assert_eq!(
            app.status_message.as_deref(),
            Some("Sessions refreshed: none new or deleted")
        );
    }

    #[test]
    fn a_timed_refresh_is_silent_until_f5_asks_for_the_one_already_running() {
        let mut app = App::new(Vec::new(), UserConfig::default());

        let (sender, receiver) = mpsc::channel();
        app.begin_session_refresh(receiver, false);
        // No spinner and no fast redraw cadence for a scan nobody asked for.
        assert!(!app.sessions_loading());
        sender.send(Ok(Vec::new())).unwrap();
        app.poll_session_load();
        assert_eq!(app.status_message, None);

        let (sender, receiver) = mpsc::channel();
        app.begin_session_refresh(receiver, false);
        app.request_session_refresh();
        assert!(app.session_refresh_requested());
        assert!(app.sessions_loading());
        sender.send(Ok(Vec::new())).unwrap();
        app.poll_session_load();
        assert_eq!(
            app.status_message.as_deref(),
            Some("Sessions refreshed: none new or deleted")
        );
    }

    #[test]
    fn f5_while_the_startup_scan_runs_neither_starts_another_nor_turns_it_into_a_refresh() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let (_sender, receiver) = mpsc::channel();
        app.begin_session_load(receiver);

        app.request_session_refresh();

        assert_eq!(app.session_load_kind, SessionLoad::Startup);
        assert!(!app.session_refresh_requested());
        assert_eq!(
            app.status_message.as_deref(),
            Some("Sessions are still loading")
        );
    }

    #[test]
    fn a_failed_f5_refresh_says_refresh_and_leaves_the_list_alone() {
        let mut app = App::new(
            vec![session("kept", "project", "2026-08-21T10:00:00Z")],
            UserConfig::default(),
        );
        let (sender, receiver) = mpsc::channel();
        app.begin_session_refresh(receiver, true);
        sender.send(Err("disk unplugged".to_string())).unwrap();

        app.poll_session_load();

        assert_eq!(ids(&app), ["kept"]);
        assert_eq!(
            app.status_message.as_deref(),
            Some("Cannot refresh sessions: disk unplugged")
        );
    }

    #[test]
    fn the_timed_refresh_runs_only_while_the_list_is_on_screen_and_idle() {
        let home = tempfile::tempdir().unwrap();
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.copilot_home = home.path().to_path_buf();
        app.last_session_scan = Instant::now() - SESSION_REFRESH_INTERVAL;

        app.view = View::Attached(1);
        app.poll_session_refresh();
        assert!(app.session_load_receiver.is_none(), "nobody sees the list");

        app.view = View::List;
        app.mode = Mode::Search;
        app.poll_session_refresh();
        assert!(
            app.session_load_receiver.is_none(),
            "rows must not move under a search being typed"
        );

        app.mode = Mode::Normal;
        app.grabbed_favorite = Some("favorite".to_string());
        app.poll_session_refresh();
        assert!(
            app.session_load_receiver.is_none(),
            "a re-sort must not move a favorite while it is being dragged"
        );

        app.grabbed_favorite = None;
        app.poll_session_refresh();
        assert!(app.session_load_receiver.is_some());
        assert!(!app.sessions_loading());
    }

    #[test]
    fn returning_to_the_list_rescans_unless_a_scan_has_only_just_finished() {
        let home = tempfile::tempdir().unwrap();
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.copilot_home = home.path().to_path_buf();
        app.last_session_scan = Instant::now();

        app.detach();
        app.poll_session_refresh();
        assert!(
            app.session_load_receiver.is_none(),
            "flicking between a session and the list must not chain scans"
        );

        app.last_session_scan = Instant::now() - SESSION_REFRESH_MIN_GAP;
        app.poll_session_refresh();
        assert!(app.session_load_receiver.is_some());
    }

    #[test]
    fn background_catalog_keeps_a_launch_project_with_no_sessions() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join(".git")).unwrap();
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.set_cwd_context(temp.path().to_string_lossy().to_string(), false);
        let launch_project = app.cwd_project.clone().unwrap();

        app.apply_loaded_catalog(Vec::new());

        assert!(app
            .unique_projects
            .iter()
            .any(|project| project.eq_ignore_ascii_case(&launch_project)));
    }

    #[test]
    fn an_added_project_with_no_sessions_survives_the_catalog_being_reloaded() {
        let temp = tempfile::tempdir().unwrap();
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.disable_config_persistence();
        let project = app.add_project(temp.path()).unwrap();

        // The background scan replaces the project list wholesale; anything not
        // rebuilt from config would vanish the first time it finished.
        app.apply_loaded_catalog(Vec::new());

        assert_eq!(app.unique_projects, vec![project.clone()]);
        assert_eq!(app.config.projects, vec![project]);
    }

    #[test]
    fn adding_a_project_filters_to_it_so_the_next_new_session_starts_there() {
        let temp = tempfile::tempdir().unwrap();
        let mut app = App::new(
            vec![session(
                "elsewhere",
                "other-project",
                "2026-08-14T12:00:00Z",
            )],
            UserConfig::default(),
        );
        app.disable_config_persistence();

        let project = app.add_project(temp.path()).unwrap();

        assert_eq!(app.project_filter.as_deref(), Some(project.as_str()));
        assert!(app.filtered_indices.is_empty(), "it has no sessions yet");
        assert_eq!(app.new_session_dir(), Some(project));
    }

    #[test]
    fn an_added_project_that_also_has_sessions_is_listed_once() {
        let temp = tempfile::tempdir().unwrap();
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.disable_config_persistence();
        let project = app.add_project(temp.path()).unwrap();
        let session_dir = temp.path().join("session-state");
        std::fs::create_dir(&session_dir).unwrap();

        app.apply_loaded_catalog(vec![Session {
            dir_path: session_dir,
            // Windows paths compare case-insensitively everywhere else in CST.
            ..session("first", &project.to_uppercase(), "2026-08-14T12:00:00Z")
        }]);

        assert_eq!(app.unique_projects.len(), 1, "{:?}", app.unique_projects);
    }

    #[test]
    fn an_added_project_whose_folder_was_deleted_is_no_longer_offered() {
        let temp = tempfile::tempdir().unwrap();
        let gone = temp.path().join("gone");
        let config = UserConfig {
            projects: vec![gone.to_string_lossy().to_string()],
            ..UserConfig::default()
        };

        let app = App::new(Vec::new(), config);

        assert!(app.unique_projects.is_empty());
    }

    #[test]
    fn projects_with_sessions_come_before_added_ones_that_have_none_yet() {
        let temp = tempfile::tempdir().unwrap();
        let config = UserConfig {
            projects: vec![temp.path().to_string_lossy().to_string()],
            ..UserConfig::default()
        };

        let app = App::new(
            vec![session("old", "busy-project", "2020-01-01T00:00:00Z")],
            config,
        );

        assert_eq!(
            app.unique_projects,
            vec![
                "busy-project".to_string(),
                temp.path().to_string_lossy().to_string()
            ]
        );
    }

    #[test]
    fn favorites_lead_only_in_fully_unfiltered_view() {
        let sessions = vec![
            session("newest", "project-a", "2026-08-14T12:00:00Z"),
            session("favorite", "project-a", "2026-08-13T12:00:00Z"),
            session("oldest", "project-b", "2026-08-12T12:00:00Z"),
        ];
        let mut config = UserConfig::default();
        config.favorites.push("favorite".to_string());
        let mut app = App::new(sessions, config);

        assert_eq!(visible_ids(&app), vec!["favorite", "newest", "oldest"]);

        app.set_project_filter(Some("project-a".to_string()));
        assert_eq!(visible_ids(&app), vec!["newest", "favorite"]);

        app.set_project_filter(None);
        app.search_query = "Session".to_string();
        app.apply_filter();
        assert_eq!(visible_ids(&app), vec!["newest", "favorite", "oldest"]);
    }

    #[test]
    fn search_filters_favorites_without_crossing_metadata_boundaries() {
        let project = "D:/Workspace/SpeakingBigMapsIntoExistence";
        let mut intended = session("intended-deadbeef", project, "2026-08-14T12:00:00Z");
        intended.summary = Some("Standup Cleanup".to_string());
        let mut unrelated = session("unrelated-deadbeef", project, "2026-08-13T12:00:00Z");
        // "stand" can be assembled across "Start Benchmark" + UUID when every
        // field is concatenated, but no individual field actually matches.
        unrelated.summary = Some("Start Benchmark".to_string());
        let config = UserConfig {
            favorites: vec![intended.id.clone(), unrelated.id.clone()],
            ..UserConfig::default()
        };
        let mut app = App::new(vec![intended, unrelated], config);

        app.search_query = "stand".to_string();
        app.apply_filter();

        assert_eq!(visible_ids(&app), vec!["intended-deadbeef"]);
        assert!(!app.favorites_section_active(), "search results are flat");
    }

    #[test]
    fn search_can_still_match_each_metadata_field() {
        let project = "D:/Workspace/SpeakingBigMapsIntoExistence";
        let item = session("abc1234", project, "2026-08-14T12:00:00Z");
        let mut app = App::new(vec![item], UserConfig::default());

        for query in ["Session", "SpeakingBig", "Workspace", "abc1234"] {
            app.search_query = query.to_string();
            app.apply_filter();
            assert_eq!(visible_ids(&app), vec!["abc1234"], "query {query:?}");
        }
    }

    #[test]
    fn a_piece_of_a_session_id_finds_that_session_and_not_every_id_it_could_be_picked_out_of() {
        // "1f18" can be picked out of the second id in order (1..f..1..8), which is how
        // a fuzzy match on ids made a typed id fragment match nearly everything.
        let wanted = session(
            "1f181ad0-5c1e-4d6f-9a57-0c2b6f3e9d11",
            "project",
            "2026-08-14T12:00:00Z",
        );
        let other = session(
            "10f0a1b8-77aa-4c21-8e0d-5b9a3c44e2f0",
            "project",
            "2026-08-13T12:00:00Z",
        );
        // The helper names a session after its id, which would match on the name.
        let (mut wanted, mut other) = (wanted, other);
        wanted.summary = Some("Fix the parser".to_string());
        other.summary = Some("Write the docs".to_string());
        let mut app = App::new(vec![wanted, other], UserConfig::default());

        // As pasted: upper case from some log, and a space the selection dragged along.
        for query in ["1f18", "1F181AD0-5C1E", " 4d6f-9a57 "] {
            app.search_query = query.to_string();
            app.apply_filter();
            assert_eq!(
                visible_ids(&app),
                vec!["1f181ad0-5c1e-4d6f-9a57-0c2b6f3e9d11"],
                "query {query:?}"
            );
        }
    }

    #[test]
    fn a_whole_session_id_finds_its_session_from_inside_another_project_and_past_hidden_rules() {
        let here = session("here-0001", "C:/work/here", "2026-08-14T12:00:00Z");
        let mut elsewhere = session(
            "1f181ad0-5c1e-4d6f-9a57-0c2b6f3e9d11",
            "C:/work/elsewhere",
            "2026-08-13T12:00:00Z",
        );
        elsewhere.summary = Some("Your objective: a hidden one".to_string());
        let config = UserConfig {
            hidden_title_prefixes: vec!["Your objective:".to_string()],
            ..UserConfig::default()
        };
        let mut app = App::new(vec![here, elsewhere], config);
        app.set_project_filter(Some("C:/work/here".to_string()));

        // A piece of the id is an ordinary search, and stays inside what is listed.
        app.search_query = "1f181ad0".to_string();
        app.apply_filter();
        assert!(visible_ids(&app).is_empty());

        // The whole id can only mean that session, wherever it lives.
        app.search_query = "1F181AD0-5c1e-4d6f-9a57-0c2b6f3e9d11 ".to_string();
        app.apply_filter();
        assert_eq!(
            visible_ids(&app),
            vec!["1f181ad0-5c1e-4d6f-9a57-0c2b6f3e9d11"]
        );
    }

    #[test]
    fn clearing_drops_the_search_and_the_project_filter_together_and_says_which_were_on() {
        let favorite = session("fav", "C:/work/a", "2026-08-10T12:00:00Z");
        let recent = session("recent", "C:/work/b", "2026-08-14T12:00:00Z");
        let config = UserConfig {
            favorites: vec!["fav".to_string()],
            ..UserConfig::default()
        };
        let mut app = App::new(vec![favorite, recent], config);
        app.disable_config_persistence();
        assert_eq!(app.clear_narrowing(), "Nothing to clear");

        app.search_query = "recent".to_string();
        app.apply_filter();
        assert!(!app.favorites_section_active());
        assert_eq!(app.clear_narrowing(), "Search cleared");
        assert!(
            app.favorites_section_active(),
            "the favorites group is what a stuck search took away"
        );
        assert_eq!(visible_ids(&app), vec!["fav", "recent"]);

        app.set_project_filter(Some("C:/work/b".to_string()));
        assert_eq!(app.clear_narrowing(), "Filter cleared");

        app.set_project_filter(Some("C:/work/b".to_string()));
        app.search_query = "recent".to_string();
        app.apply_filter();
        assert_eq!(app.clear_narrowing(), "Search and filter cleared");
        assert_eq!(visible_ids(&app), vec!["fav", "recent"]);
    }

    #[test]
    fn a_change_of_filter_never_leaves_the_selection_below_the_last_row_drawn() {
        let sessions = (0..30)
            .map(|n| {
                session(
                    &format!("s{n:02}"),
                    "project",
                    &format!("2026-08-{:02}T12:00:00Z", 30 - n),
                )
            })
            .collect();
        let mut app = App::new(sessions, UserConfig::default());
        app.visible_rows = 5;
        app.select_row(usize::MAX);
        assert_eq!((app.selected, app.scroll_offset), (29, 25));

        // A rescan or the hidden toggle re-filters with the selection where it was.
        // Scrolling to the top regardless left the highlight out of sight.
        app.apply_filter();
        assert_eq!(app.selected, 29);
        assert!((app.scroll_offset..app.scroll_offset + 5).contains(&app.selected));

        // A new query is a new list: its first row.
        app.search_query = "s1".to_string();
        app.refilter_from_top();
        assert_eq!((app.selected, app.scroll_offset), (0, 0));
    }

    #[test]
    fn moving_by_a_screenful_stops_at_either_end_and_keeps_the_selection_in_view() {
        let sessions = (0..12)
            .map(|n| {
                session(
                    &format!("s{n:02}"),
                    "project",
                    &format!("2026-08-{:02}T12:00:00Z", 30 - n),
                )
            })
            .collect();
        let mut app = App::new(sessions, UserConfig::default());
        app.visible_rows = 5;

        app.move_by(5);
        assert_eq!((app.selected, app.scroll_offset), (5, 1));
        app.move_by(5);
        app.move_by(5);
        assert_eq!((app.selected, app.scroll_offset), (11, 7));
        app.move_by(-5);
        assert_eq!((app.selected, app.scroll_offset), (6, 6));
        app.move_by(-50);
        assert_eq!((app.selected, app.scroll_offset), (0, 0));
    }

    #[test]
    fn hidden_title_prefixes_filter_sessions_and_can_be_temporarily_shown() {
        let mut hidden = session("hidden", "project", "2026-08-14T12:00:00Z");
        hidden.summary = Some("Your objective: investigate the issue".to_string());
        let mut differently_cased = session("hidden-case", "project", "2026-08-13T12:00:00Z");
        differently_cased.summary = Some("YOUR OBJECTIVE: test another path".to_string());
        let visible = session("visible", "project", "2026-08-12T12:00:00Z");
        let config = UserConfig {
            hidden_title_prefixes: vec!["Your objective:".to_string()],
            ..UserConfig::default()
        };
        let mut app = App::new(vec![hidden, differently_cased, visible], config);

        assert_eq!(visible_ids(&app), vec!["visible"]);

        assert!(app.toggle_hidden_sessions());
        assert_eq!(visible_ids(&app), vec!["hidden", "hidden-case", "visible"]);

        assert!(!app.toggle_hidden_sessions());
        assert_eq!(visible_ids(&app), vec!["visible"]);
    }

    fn three_projects() -> App {
        let mut app = App::new(
            vec![
                session("a-new", "C:/work/a", "2026-08-14T12:00:00Z"),
                session("b-one", "C:/work/b", "2026-08-13T12:00:00Z"),
                session("a-old", "C:/work/a", "2026-08-12T12:00:00Z"),
                session("c-one", "C:/work/c", "2026-08-11T12:00:00Z"),
            ],
            UserConfig::default(),
        );
        app.disable_config_persistence();
        app
    }

    #[test]
    fn hiding_the_highlighted_sessions_project_takes_all_its_sessions_and_says_how_to_undo_it() {
        let mut app = three_projects();
        assert_eq!(visible_ids(&app), vec!["a-new", "b-one", "a-old", "c-one"]);

        let message = app.toggle_selected_project_hidden().unwrap().unwrap();

        assert_eq!(visible_ids(&app), vec!["b-one", "c-one"]);
        assert_eq!(app.config.hidden_projects, vec!["C:/work/a"]);
        assert!(message.contains("2 sessions"), "{message}");
        assert!(
            message.contains("H shows hidden") && message.contains("h there brings it back"),
            "one key removed a whole project, so the message has to name the way back: {message}"
        );
        assert_eq!(
            app.selected_session().map(|session| session.id.as_str()),
            Some("b-one"),
            "the highlight lands on what followed, not at the top or nowhere"
        );
        assert!(
            !app.unique_projects
                .iter()
                .any(|project| project == "C:/work/a"),
            "the project filter does not list it either"
        );
    }

    #[test]
    fn the_list_counts_what_the_hidden_rules_keep_out_of_it_so_the_header_can_say_rows_are_missing()
    {
        let mut app = three_projects();
        assert_eq!(app.hidden_count, 0);

        app.toggle_selected_project_hidden().unwrap();
        assert_eq!(app.hidden_count, 2);

        app.set_project_filter(Some("C:/work/b".to_string()));
        assert_eq!(
            app.hidden_count, 0,
            "nothing is missing from this project's list"
        );

        app.set_project_filter(None);
        app.toggle_hidden_sessions();
        assert_eq!(visible_ids(&app).len(), 4);
        assert_eq!(
            app.hidden_count, 2,
            "shown for now, they are still the ones normally hidden"
        );
    }

    #[test]
    fn hiding_a_project_with_a_long_name_still_says_how_to_bring_it_back_within_the_screen() {
        let mut app = App::new(
            vec![session(
                "long",
                "C:/work/a-folder-name-that-goes-on-for-much-longer-than-any-status-line-has-room-for",
                "2026-08-14T12:00:00Z",
            )],
            UserConfig::default(),
        );
        app.disable_config_persistence();

        let message = app.toggle_selected_project_hidden().unwrap().unwrap();

        assert!(message.ends_with("h there brings it back"), "{message}");
        assert!(
            crate::text::display_width(&message) < 110,
            "the way back is at the end, so the message has to fit: {message}"
        );
    }

    #[test]
    fn a_hidden_project_is_brought_back_with_the_same_key_while_hidden_sessions_are_shown() {
        let mut app = three_projects();
        app.toggle_selected_project_hidden().unwrap();

        assert!(app.toggle_hidden_sessions());
        assert_eq!(visible_ids(&app), vec!["a-new", "b-one", "a-old", "c-one"]);
        assert!(app
            .unique_projects
            .iter()
            .any(|project| project == "C:/work/a"));
        app.selected = 2;
        let message = app.toggle_selected_project_hidden().unwrap().unwrap();

        assert!(message.starts_with("Showing project"), "{message}");
        assert!(app.config.hidden_projects.is_empty());
        assert_eq!(
            app.selected_session().map(|session| session.id.as_str()),
            Some("a-old"),
            "the session it was pressed on keeps the highlight"
        );
        assert!(!app.toggle_hidden_sessions());
        assert_eq!(visible_ids(&app), vec!["a-new", "b-one", "a-old", "c-one"]);
    }

    #[test]
    fn filtering_to_a_hidden_project_shows_it_because_an_empty_list_would_explain_nothing() {
        // CST starts filtered to the folder it was run from. Run inside a hidden
        // project, it would otherwise open on an empty list.
        let mut app = App::new(
            three_projects().sessions.clone(),
            UserConfig {
                hidden_projects: vec!["c:/WORK/a".to_string()],
                ..UserConfig::default()
            },
        );
        app.disable_config_persistence();
        assert_eq!(visible_ids(&app), vec!["b-one", "c-one"]);

        app.set_project_filter(Some("C:/work/a".to_string()));
        assert_eq!(visible_ids(&app), vec!["a-new", "a-old"]);

        // Hidden again from there, the filter is dropped, or the key would seem to
        // have done nothing.
        app.config.hidden_projects.clear();
        app.toggle_selected_project_hidden().unwrap();
        assert_eq!(app.project_filter, None);
        assert_eq!(visible_ids(&app), vec!["b-one", "c-one"]);
    }

    #[test]
    fn a_session_without_a_project_folder_cannot_be_hidden_because_that_would_hide_all_such() {
        let mut app = App::new(
            vec![
                session("no-project", "", "2026-08-14T12:00:00Z"),
                session("also-none", "", "2026-08-13T12:00:00Z"),
            ],
            UserConfig::default(),
        );
        app.disable_config_persistence();

        let message = app.toggle_selected_project_hidden().unwrap().unwrap();

        assert!(message.contains("no project folder"), "{message}");
        assert!(app.config.hidden_projects.is_empty());
        assert_eq!(visible_ids(&app), vec!["no-project", "also-none"]);
    }

    #[test]
    fn a_project_hidden_in_another_cst_leaves_this_ones_list_too() {
        let mut app = three_projects();
        let persisted = UserConfig {
            hidden_projects: vec!["C:/work/a".to_string()],
            ..UserConfig::default()
        };

        app.adopt_persisted_config(persisted);

        assert_eq!(visible_ids(&app), vec!["b-one", "c-one"]);
        assert!(!app
            .unique_projects
            .iter()
            .any(|project| project == "C:/work/a"));
    }

    #[test]
    fn hidden_path_prefixes_match_path_components() {
        let in_tmp = Session {
            cwd: "/tmp/cst-work/project".to_string(),
            ..session("tmp-session", "project", "2026-08-14T12:00:00Z")
        };
        let tmp_exact = Session {
            cwd: "/tmp".to_string(),
            ..session("tmp-exact", "project", "2026-08-13T12:00:00Z")
        };
        let similar = Session {
            cwd: "/tmp2/project".to_string(),
            ..session("tmp2-session", "project", "2026-08-12T12:00:00Z")
        };
        let config = UserConfig {
            hidden_path_prefixes: vec!["/tmp".to_string()],
            ..UserConfig::default()
        };
        let mut app = App::new(vec![in_tmp, tmp_exact, similar], config);

        assert_eq!(visible_ids(&app), vec!["tmp2-session"]);

        app.toggle_hidden_sessions();
        assert_eq!(
            visible_ids(&app),
            vec!["tmp-session", "tmp-exact", "tmp2-session"]
        );
    }

    #[test]
    fn a_hidden_path_written_as_a_bare_folder_name_hides_that_folder_wherever_it_is() {
        // The list shows a project as `agentic\research`, so that is what gets typed
        // into the setting. Compared with the start of `D:\Workspace\agentic\…` it
        // matched nothing, and the setting looked as if it was never applied.
        let root = if cfg!(windows) {
            r"D:\Workspace"
        } else {
            "/work"
        };
        let at = |parts: &[&str]| {
            let mut path = std::path::PathBuf::from(root);
            path.extend(parts);
            path.to_string_lossy().into_owned()
        };
        let named = |id: &str, parts: &[&str]| Session {
            cwd: at(parts),
            ..session(id, "project", "2026-08-14T12:00:00Z")
        };
        let sessions = vec![
            named("in-project", &["agentic", "research"]),
            named("project-itself", &["agentic"]),
            named("longer-name", &["agentic-two", "research"]),
            named("elsewhere", &["other", "research"]),
        ];
        let visible_with = |prefix: &str| {
            let config = UserConfig {
                hidden_path_prefixes: vec![prefix.to_string()],
                ..UserConfig::default()
            };
            visible_ids(&App::new(sessions.clone(), config))
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            visible_with("agentic"),
            vec!["longer-name", "elsewhere"],
            "a whole folder name, not the start of one"
        );
        assert_eq!(
            visible_with(&format!("agentic{}research", std::path::MAIN_SEPARATOR)),
            vec!["project-itself", "longer-name", "elsewhere"],
            "two names are a run of two folders"
        );
        assert_eq!(
            visible_with("agentic/research"),
            vec!["project-itself", "longer-name", "elsewhere"],
            "a forward slash is a separator on Windows as well"
        );
        assert_eq!(
            visible_with(&at(&["agentic"])),
            vec!["longer-name", "elsewhere"],
            "a path from the root still hides the folder and what is in it"
        );
        assert_eq!(
            visible_with("research"),
            vec!["project-itself"],
            "a name hides every folder called that"
        );
    }

    #[test]
    fn favorites_keep_their_arranged_order_regardless_of_sort() {
        let sessions = vec![
            session("zebra", "project", "2026-08-14T12:00:00Z"),
            session("beta", "project", "2026-08-13T12:00:00Z"),
            session("alpha", "project", "2026-08-12T12:00:00Z"),
        ];
        let mut config = UserConfig::default();
        // Deliberately not alphabetical: the arrangement is the user's, and a sort
        // change must not quietly rewrite it.
        config.favorites.push("beta".to_string());
        config.favorites.push("alpha".to_string());
        let mut app = App::new(sessions, config);

        assert_eq!(visible_ids(&app), vec!["beta", "alpha", "zebra"]);

        app.cycle_sort();
        app.cycle_sort();
        assert_eq!(visible_ids(&app), vec!["beta", "alpha", "zebra"]);
    }

    /// Three favorites arranged `beta, alpha, zebra`, with the cursor on `alpha`.
    fn reorderable_app() -> App {
        let sessions = vec![
            session("zebra", "project", "2026-08-14T12:00:00Z"),
            session("beta", "project", "2026-08-13T12:00:00Z"),
            session("alpha", "project", "2026-08-12T12:00:00Z"),
        ];
        let mut config = UserConfig::default();
        for id in ["beta", "alpha", "zebra"] {
            config.favorites.push(id.to_string());
        }
        let mut app = App::new(sessions, config);
        app.disable_config_persistence();
        app.selected = 1;
        app
    }

    #[test]
    fn grabbing_a_favorite_and_moving_it_rewrites_the_order() {
        let mut app = reorderable_app();

        app.toggle_favorite_grab();
        assert_eq!(app.grabbed_favorite.as_deref(), Some("alpha"));

        app.move_grabbed_favorite(-1);

        assert_eq!(app.config.favorites, vec!["alpha", "beta", "zebra"]);
        assert_eq!(visible_ids(&app), vec!["alpha", "beta", "zebra"]);
    }

    #[test]
    fn opening_command_palette_releases_an_active_favorite_grab() {
        let mut app = reorderable_app();
        app.toggle_favorite_grab();
        assert!(app.grabbed_favorite.is_some());

        app.open_command_palette();

        assert!(app.grabbed_favorite.is_none());
        assert!(app.command_palette.is_some());
    }

    #[test]
    fn reorder_favorite_palette_command_is_disabled_while_filtering() {
        let mut app = reorderable_app();
        app.search_query = "alpha".to_string();
        app.apply_filter();
        app.open_command_palette();

        let reorder = crate::command_palette::filtered_commands(&app)
            .into_iter()
            .find(|command| command.id == crate::command_palette::CommandId::ReorderFavorite)
            .unwrap();

        assert!(!reorder.enabled);
        assert!(reorder
            .unavailable_reason
            .is_some_and(|reason| reason.contains("unfiltered favorites")));
    }

    #[test]
    fn the_cursor_follows_the_item_being_moved() {
        let mut app = reorderable_app();
        app.toggle_favorite_grab();

        app.move_grabbed_favorite(-1);

        // Losing the cursor mid-move would make a second press move a different row.
        assert_eq!(app.selected, 0);
        assert_eq!(
            app.selected_session().map(|session| session.id.as_str()),
            Some("alpha")
        );
    }

    #[test]
    fn moving_stops_at_the_ends_instead_of_wrapping() {
        let mut app = reorderable_app();
        app.selected = 0;
        app.toggle_favorite_grab();

        app.move_grabbed_favorite(-1);
        assert_eq!(app.config.favorites, vec!["beta", "alpha", "zebra"]);

        app.selected = 2;
        app.release_favorite_grab();
        app.toggle_favorite_grab();
        app.move_grabbed_favorite(1);
        assert_eq!(app.config.favorites, vec!["beta", "alpha", "zebra"]);
    }

    #[test]
    fn a_favorite_cannot_be_moved_below_the_ordinary_sessions() {
        let sessions = vec![
            session("plain", "project", "2026-08-14T12:00:00Z"),
            session("beta", "project", "2026-08-13T12:00:00Z"),
            session("alpha", "project", "2026-08-12T12:00:00Z"),
        ];
        let config = UserConfig {
            favorites: vec!["beta".to_string(), "alpha".to_string()],
            ..Default::default()
        };
        let mut app = App::new(sessions, config);
        app.disable_config_persistence();
        // The last favorite, sitting directly above the ordinary sessions.
        app.selected = 1;
        app.toggle_favorite_grab();

        app.move_grabbed_favorite(1);

        // Moving down must not push it out of the group or drag `plain` in.
        assert_eq!(app.config.favorites, vec!["beta", "alpha"]);
        assert_eq!(visible_ids(&app), vec!["beta", "alpha", "plain"]);
    }

    #[test]
    fn moving_steps_over_favorites_whose_sessions_are_gone() {
        let sessions = vec![
            session("beta", "project", "2026-08-13T12:00:00Z"),
            session("alpha", "project", "2026-08-12T12:00:00Z"),
        ];
        // `ghost` is a favorite whose session directory no longer exists, so it is
        // kept in the config but never listed.
        let config = UserConfig {
            favorites: vec!["beta".to_string(), "ghost".to_string(), "alpha".to_string()],
            ..Default::default()
        };
        let mut app = App::new(sessions, config);
        app.disable_config_persistence();
        app.selected = 1;
        app.toggle_favorite_grab();

        app.move_grabbed_favorite(-1);

        // One press moves one *visible* row; swapping with `ghost` would look stuck.
        assert_eq!(visible_ids(&app), vec!["alpha", "beta"]);
        assert_eq!(app.config.favorites, vec!["alpha", "beta", "ghost"]);
    }

    #[test]
    fn only_favorites_can_be_grabbed() {
        let sessions = vec![
            session("plain", "project", "2026-08-14T12:00:00Z"),
            session("starred", "project", "2026-08-13T12:00:00Z"),
        ];
        let mut config = UserConfig::default();
        config.favorites.push("starred".to_string());
        let mut app = App::new(sessions, config);
        app.disable_config_persistence();
        // Row 1 is the unstarred session, since the favorite leads the list.
        app.selected = 1;

        let message = app.toggle_favorite_grab();

        assert!(app.grabbed_favorite.is_none());
        assert!(message.is_some_and(|text| text.contains("Only favorites")));
    }

    #[test]
    fn reordering_is_refused_while_the_list_is_filtered() {
        let mut app = reorderable_app();
        app.search_query = "session".to_string();
        app.apply_filter();

        let message = app.toggle_favorite_grab();

        // The group is not shown while filtering, so moving within it would be
        // rearranging something the user cannot see.
        assert!(app.grabbed_favorite.is_none());
        assert!(message.is_some_and(|text| text.contains("Clear the filter")));
    }

    #[test]
    fn newly_starred_sessions_are_appended_rather_than_sorted_in() {
        let mut app = reorderable_app();
        app.config.favorites = vec!["beta".to_string()];
        app.apply_filter();
        app.selected = visible_ids(&app)
            .iter()
            .position(|&id| id == "alpha")
            .expect("alpha is listed");

        app.toggle_selected_favorite().expect("save is disabled");

        assert_eq!(app.config.favorites, vec!["beta", "alpha"]);
    }

    #[test]
    fn headers_are_only_budgeted_when_a_favorites_group_is_shown() {
        let mut app = reorderable_app();
        // Every session is a favorite here, so there is no trailing group to label.
        assert_eq!(app.list_header_lines(), 1);

        app.config.favorites = vec!["beta".to_string()];
        app.apply_filter();
        assert_eq!(app.list_header_lines(), 2);

        app.config.favorites.clear();
        app.apply_filter();
        assert_eq!(app.list_header_lines(), 0);
    }

    /// A pull request with one changed file and no patch yet, as the fast path
    /// produces it.
    fn cached_pull(number: u64, updated_at: &str) -> GithubItem {
        use crate::github::{Author, ChangedFile, ItemCommon, PullRequest, RepositoryRef};
        GithubItem::PullRequest(PullRequest {
            common: ItemCommon {
                repository: RepositoryRef {
                    host: "github.com".to_string(),
                    owner: "octo".to_string(),
                    name: "widgets".to_string(),
                },
                number,
                title: format!("Change {number}"),
                state: "open".to_string(),
                author: Author {
                    login: "monalisa".to_string(),
                },
                labels: Vec::new(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: updated_at.to_string(),
                url: String::new(),
                body: String::new(),
            },
            draft: false,
            merged: false,
            mergeable_state: None,
            base_ref: "main".to_string(),
            head_ref: "feature".to_string(),
            additions: 1,
            deletions: 0,
            changed_files: 1,
            discussion: Vec::new(),
            files: vec![ChangedFile {
                path: "src/lib.rs".to_string(),
                status: "modified".to_string(),
                additions: 1,
                deletions: 0,
                changes: 1,
                patch: None,
            }],
            patches_loaded: false,
        })
    }

    fn cached_discussion(number: u64, updated_at: &str) -> GithubItem {
        use crate::github::{Author, ItemCommon, RepositoryDiscussion, RepositoryRef};
        GithubItem::Discussion(RepositoryDiscussion {
            common: ItemCommon {
                repository: RepositoryRef {
                    host: "github.com".to_string(),
                    owner: "octo".to_string(),
                    name: "widgets".to_string(),
                },
                number,
                title: format!("Discussion {number}"),
                state: "open".to_string(),
                author: Author {
                    login: "monalisa".to_string(),
                },
                labels: Vec::new(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: updated_at.to_string(),
                url: String::new(),
                body: String::new(),
            },
            category: "General".to_string(),
            answerable: false,
            answered: false,
            answer_chosen_at: None,
            upvote_count: 0,
            reactions: Vec::new(),
            comments: Vec::new(),
        })
    }

    #[test]
    fn ambiguous_number_is_cached_by_kind_and_can_choose_discussion() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let cwd = PathBuf::from("C:/Workspace/widgets");
        app.github_repositories
            .insert(cwd.clone(), Some(repository()));
        app.github_inspector = Some(GithubInspector::number_prompt());
        {
            let inspector = app.github_inspector.as_mut().unwrap();
            inspector.request_id = 42;
            inspector.request_cwd = Some(cwd.clone());
            inspector.number = Some(7);
        }
        app.apply_github_result(GithubLoadResult {
            request_id: 42,
            result: Ok(crate::github::FetchedItem {
                repository: repository(),
                item: GithubItem::Ambiguous {
                    issue_or_pull_request: Box::new(cached_pull(7, "2026-01-02T00:00:00Z")),
                    discussion: Box::new(cached_discussion(7, "2026-01-03T00:00:00Z")),
                },
                discussion_checked: true,
            }),
            lookup_kind: crate::github::GithubLookupKind::Auto,
            revalidation: false,
            reference_generation: None,
        });

        assert!(matches!(
            app.github_inspector.as_ref().unwrap().screen,
            GithubInspectorScreen::Choose { .. }
        ));
        assert!(app
            .cached_github_item(&cwd, 7, crate::github::GithubLookupKind::IssueOrPullRequest)
            .is_some());
        assert!(app
            .cached_github_item(&cwd, 7, crate::github::GithubLookupKind::Discussion)
            .is_some());

        app.choose_github_item(crate::github::GithubLookupKind::Discussion);
        assert!(matches!(
            app.github_inspector.as_ref().unwrap().ready_item().unwrap(),
            GithubItem::Discussion(_)
        ));
    }

    #[test]
    fn ambiguous_revalidation_replaces_an_auto_cached_candidate_with_chooser() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let cwd = PathBuf::from("C:/Workspace/widgets");
        app.github_repositories
            .insert(cwd.clone(), Some(repository()));
        let pull = cached_pull(7, "2026-01-02T00:00:00Z");
        app.store_github_item(repository(), pull.clone());
        app.github_inspector = Some(GithubInspector::number_prompt());
        {
            let inspector = app.github_inspector.as_mut().unwrap();
            inspector.request_id = 42;
            inspector.request_cwd = Some(cwd);
            inspector.number = Some(7);
            inspector.lookup_kind = crate::github::GithubLookupKind::Auto;
            inspector.screen = GithubInspectorScreen::Ready(pull.clone());
        }

        app.apply_github_result(GithubLoadResult {
            request_id: 42,
            result: Ok(crate::github::FetchedItem {
                repository: repository(),
                item: GithubItem::Ambiguous {
                    issue_or_pull_request: Box::new(pull),
                    discussion: Box::new(cached_discussion(7, "2026-01-03T00:00:00Z")),
                },
                discussion_checked: true,
            }),
            lookup_kind: crate::github::GithubLookupKind::Auto,
            revalidation: true,
            reference_generation: None,
        });

        assert!(matches!(
            app.github_inspector.as_ref().unwrap().screen,
            GithubInspectorScreen::Choose { .. }
        ));
    }

    #[test]
    fn copilot_review_results_update_only_the_pull_request_that_requested_them() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let mut inspector = GithubInspector::number_prompt();
        inspector.request_id = 42;
        inspector.screen = GithubInspectorScreen::Ready(cached_pull(7, "2026-01-02T00:00:00Z"));
        inspector.copilot_review_status = CopilotReviewStatus::Requesting;
        app.github_inspector = Some(inspector);

        app.apply_copilot_review_result(GithubReviewResult {
            request_id: 41,
            result: Ok(()),
        });
        assert_eq!(
            app.github_inspector.as_ref().unwrap().copilot_review_status,
            CopilotReviewStatus::Requesting
        );

        app.apply_copilot_review_result(GithubReviewResult {
            request_id: 42,
            result: Ok(()),
        });
        assert_eq!(
            app.github_inspector.as_ref().unwrap().copilot_review_status,
            CopilotReviewStatus::Requested
        );
    }

    #[test]
    fn copilot_review_failure_remains_visible_for_retry() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let mut inspector = GithubInspector::number_prompt();
        inspector.request_id = 42;
        inspector.screen = GithubInspectorScreen::Ready(cached_pull(7, "2026-01-02T00:00:00Z"));
        inspector.copilot_review_status = CopilotReviewStatus::Requesting;
        app.github_inspector = Some(inspector);

        app.apply_copilot_review_result(GithubReviewResult {
            request_id: 42,
            result: Err(GithubError {
                kind: crate::github::GithubErrorKind::Cli,
                message: "review unavailable".to_string(),
            }),
        });

        assert_eq!(
            app.github_inspector.as_ref().unwrap().copilot_review_status,
            CopilotReviewStatus::Failed("review unavailable".to_string())
        );
    }

    #[test]
    fn pull_request_comment_filter_cycles_and_returns_to_the_top() {
        let mut inspector = GithubInspector::number_prompt();
        inspector.screen = GithubInspectorScreen::Ready(cached_pull(7, "2026-01-02T00:00:00Z"));
        inspector.tab = GithubTab::Comments;
        inspector.scroll_offsets[GithubTab::Comments.index()] = 12;
        inspector.max_scroll = 30;

        inspector.cycle_comment_filter();
        assert_eq!(inspector.comment_filter, GithubCommentFilter::Unresolved);
        assert_eq!(inspector.active_scroll(), 0);
        assert_eq!(inspector.max_scroll, 0);

        inspector.cycle_comment_filter();
        assert_eq!(inspector.comment_filter, GithubCommentFilter::Resolved);
        inspector.cycle_comment_filter();
        assert_eq!(inspector.comment_filter, GithubCommentFilter::All);
    }

    #[test]
    fn navigation_resets_preserve_the_inspectors_configured_comment_filter() {
        let mut inspector =
            GithubInspector::number_prompt_with_filter(GithubCommentFilter::Resolved);
        inspector.tab = GithubTab::Comments;
        inspector.scroll_offsets[GithubTab::Comments.index()] = 12;

        inspector.reset_navigation();

        assert_eq!(inspector.comment_filter, GithubCommentFilter::Resolved);
        assert_eq!(inspector.tab, GithubTab::Overview);
        assert_eq!(inspector.active_scroll(), 0);
    }

    #[test]
    fn issue_only_rest_revalidation_cannot_erase_known_collision() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let cwd = PathBuf::from("C:/Workspace/widgets");
        app.github_repositories
            .insert(cwd.clone(), Some(repository()));
        app.github_inspector = Some(GithubInspector::number_prompt());
        {
            let inspector = app.github_inspector.as_mut().unwrap();
            inspector.request_id = 42;
            inspector.request_cwd = Some(cwd);
            inspector.number = Some(7);
            inspector.lookup_kind = crate::github::GithubLookupKind::Auto;
            inspector.screen = GithubInspectorScreen::Choose {
                issue_or_pull_request: Box::new(cached_pull(7, "2026-01-02T00:00:00Z")),
                discussion: Box::new(cached_discussion(7, "2026-01-03T00:00:00Z")),
            };
        }

        app.apply_github_result(GithubLoadResult {
            request_id: 42,
            result: Ok(crate::github::FetchedItem {
                repository: repository(),
                item: cached_pull(7, "2026-01-04T00:00:00Z"),
                discussion_checked: false,
            }),
            lookup_kind: crate::github::GithubLookupKind::Auto,
            revalidation: true,
            reference_generation: None,
        });

        assert!(matches!(
            app.github_inspector.as_ref().unwrap().screen,
            GithubInspectorScreen::Choose { .. }
        ));
    }

    #[test]
    fn explicit_discussion_fetch_preserves_known_ambiguous_reference_kind() {
        use crate::github::{ReferenceKind, ReferenceState, ReferenceStatus};

        let mut app = App::new(Vec::new(), UserConfig::default());
        let repository = repository();
        app.github_references.insert(
            (repository.clone(), 7),
            Some(ReferenceStatus {
                kind: ReferenceKind::Ambiguous,
                state: ReferenceState::Open,
            }),
        );

        app.store_fetched_github_item(
            repository.clone(),
            cached_discussion(7, "2026-01-03T00:00:00Z"),
            crate::github::GithubLookupKind::Discussion,
            None,
        );

        assert_eq!(
            app.github_references[&(repository, 7)].unwrap().kind,
            ReferenceKind::Ambiguous
        );
    }

    #[test]
    fn explicit_fetch_without_combined_lookup_does_not_claim_unique_reference_kind() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let repository = repository();

        app.store_fetched_github_item(
            repository.clone(),
            cached_discussion(7, "2026-01-03T00:00:00Z"),
            crate::github::GithubLookupKind::Discussion,
            None,
        );

        assert!(!app.github_references.contains_key(&(repository, 7)));
    }

    #[test]
    fn reference_styling_is_scoped_to_the_repository_that_was_asked() {
        use crate::github::{ReferenceKind, ReferenceState, ReferenceStatus};

        let mut app = App::new(Vec::new(), UserConfig::default());
        let open_issue = ReferenceStatus {
            kind: ReferenceKind::Issue,
            state: ReferenceState::Open,
        };
        app.github_reference_repo = Some(repository());
        app.github_references
            .insert((repository(), 11), Some(open_issue));
        // A number that turned out not to be a reference is remembered as such,
        // so it is never asked about again.
        app.github_references.insert((repository(), 314), None);

        assert_eq!(app.github_reference_status(11), Some(open_issue));
        assert_eq!(app.github_reference_status(314), None);
        assert_eq!(app.github_reference_status(99), None);
        assert!(app.github_references.contains_key(&(repository(), 314)));

        // The same number in a different repository is a different thing.
        let other = crate::github::RepositoryRef {
            host: "github.com".to_string(),
            owner: "octo".to_string(),
            name: "gadgets".to_string(),
        };
        app.github_reference_repo = Some(other);
        assert_eq!(app.github_reference_status(11), None);
    }

    #[test]
    fn pane_switch_updates_reference_repository_even_while_a_request_is_running() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = app_with(true);
        let current = repository();
        app.github_repositories
            .insert(directory.path().to_path_buf(), Some(current.clone()));
        app.github_reference_repo = Some(crate::github::RepositoryRef {
            host: "github.com".to_string(),
            owner: "old".to_string(),
            name: "repository".to_string(),
        });
        let (_sender, receiver) = mpsc::channel();
        app.github_reference_receiver = Some(receiver);

        let (program, args) = if cfg!(windows) {
            (
                "cmd.exe".to_string(),
                vec!["/c".to_string(), "ping -n 3 127.0.0.1 >nul".to_string()],
            )
        } else {
            (
                "/bin/sh".to_string(),
                vec!["-c".to_string(), "sleep 2".to_string()],
            )
        };
        let events = app.mux.as_ref().unwrap().events.clone();
        let pane = Pane::spawn(
            PaneSpec {
                id: 1,
                title: "Current".to_string(),
                cwd: directory.path().to_path_buf(),
                session_id: "current-session".to_string(),
                program,
                args,
                events_path: None,
                terminal_light_mode: Some(false),
                hooks_active: false,
            },
            24,
            80,
            events,
        )
        .unwrap();
        app.mux.as_mut().unwrap().push(pane);
        app.view = View::Attached(1);

        app.refresh_github_references();

        assert_eq!(app.github_reference_repo.as_ref(), Some(&current));
        let _ = app.mux.as_mut().unwrap().shutdown();
    }

    #[test]
    fn inspecting_an_item_backfills_its_fresh_state_into_chat_decoration() {
        use crate::github::{ReferenceKind, ReferenceState, ReferenceStatus};

        let mut app = App::new(Vec::new(), UserConfig::default());
        app.github_reference_repo = Some(repository());
        app.github_references.insert(
            (repository(), 2175),
            Some(ReferenceStatus {
                kind: ReferenceKind::PullRequest,
                state: ReferenceState::Open,
            }),
        );
        let mut item = cached_pull(2175, "2026-08-21T20:50:27Z");
        if let GithubItem::PullRequest(pull) = &mut item {
            pull.common.state = "closed".to_string();
            pull.merged = true;
        }

        app.store_fetched_github_item(
            repository(),
            item,
            crate::github::GithubLookupKind::IssueOrPullRequest,
            None,
        );

        assert_eq!(
            app.github_reference_status(2175),
            Some(ReferenceStatus {
                kind: ReferenceKind::PullRequest,
                state: ReferenceState::Merged,
            }),
            "closing the inspector must leave the chat with the fetched state"
        );

        let (sender, receiver) = mpsc::channel();
        app.github_reference_receiver = Some(receiver);
        sender
            .send(ResolvedReferences {
                repository: repository(),
                statuses: vec![(
                    2175,
                    Some(ReferenceStatus {
                        kind: ReferenceKind::PullRequest,
                        state: ReferenceState::Open,
                    }),
                )],
                periodic: false,
                periodic_batch_len: 0,
                generations: HashMap::from([(2175, 0)]),
            })
            .unwrap();
        app.poll_github_references();
        assert_eq!(
            app.github_reference_status(2175).unwrap().state,
            ReferenceState::Merged,
            "a batch started before the inspector fetch must not overwrite it"
        );

        app.store_github_item(repository(), cached_pull(2175, "2026-08-21T20:49:00Z"));
        assert_eq!(
            app.github_reference_status(2175).unwrap().state,
            ReferenceState::Merged,
            "patch/cache enrichment is not authoritative for reference state"
        );
    }

    #[test]
    fn periodic_reference_batches_update_their_repository_and_finish_the_cycle() {
        use crate::github::{ReferenceKind, ReferenceState, ReferenceStatus};

        let mut app = App::new(Vec::new(), UserConfig::default());
        let repository = repository();
        app.github_reference_periodic_remaining
            .insert(repository.clone(), (1..=41).collect());
        let closed = ReferenceStatus {
            kind: ReferenceKind::Issue,
            state: ReferenceState::Closed,
        };

        let (sender, receiver) = mpsc::channel();
        app.github_reference_receiver = Some(receiver);
        sender
            .send(ResolvedReferences {
                repository: repository.clone(),
                statuses: (1..=40).map(|number| (number, Some(closed))).collect(),
                periodic: true,
                periodic_batch_len: 40,
                generations: (1..=40).map(|number| (number, 0)).collect(),
            })
            .unwrap();
        app.poll_github_references();

        assert_eq!(
            app.github_reference_periodic_remaining[&repository],
            vec![41]
        );
        assert!(app
            .github_reference_refreshed_at
            .contains_key(&(repository.clone(), 1)));
        assert!(!app
            .github_reference_refreshed_at
            .contains_key(&(repository.clone(), 41)));
        assert_eq!(
            app.github_references[&(repository.clone(), 1)],
            Some(closed)
        );

        let (sender, receiver) = mpsc::channel();
        app.github_reference_receiver = Some(receiver);
        sender
            .send(ResolvedReferences {
                repository: repository.clone(),
                statuses: vec![(41, Some(closed))],
                periodic: true,
                periodic_batch_len: 1,
                generations: HashMap::from([(41, 0)]),
            })
            .unwrap();
        app.poll_github_references();

        assert!(!app
            .github_reference_periodic_remaining
            .contains_key(&repository));
        assert!(app
            .github_reference_refreshed_at
            .contains_key(&(repository.clone(), 41)));
        assert_eq!(app.github_references[&(repository, 41)], Some(closed));
    }

    #[test]
    fn newer_periodic_request_beats_an_older_slow_inspector_request() {
        use crate::github::{ReferenceKind, ReferenceState, ReferenceStatus};

        let mut app = App::new(Vec::new(), UserConfig::default());
        let repository = repository();
        app.github_reference_repo = Some(repository.clone());
        let inspector_generation = app.issue_github_reference_generation(repository.clone(), 7);
        let periodic_generation = app.issue_github_reference_generation(repository.clone(), 7);
        let closed = ReferenceStatus {
            kind: ReferenceKind::PullRequest,
            state: ReferenceState::Closed,
        };
        let (sender, receiver) = mpsc::channel();
        app.github_reference_receiver = Some(receiver);
        sender
            .send(ResolvedReferences {
                repository: repository.clone(),
                statuses: vec![(7, Some(closed))],
                periodic: false,
                periodic_batch_len: 0,
                generations: HashMap::from([(7, periodic_generation)]),
            })
            .unwrap();
        app.poll_github_references();

        app.store_fetched_github_item(
            repository,
            cached_pull(7, "2026-08-21T20:00:00Z"),
            crate::github::GithubLookupKind::IssueOrPullRequest,
            Some(inspector_generation),
        );

        assert_eq!(app.github_reference_status(7), Some(closed));
    }

    fn repository() -> crate::github::RepositoryRef {
        crate::github::RepositoryRef {
            host: "github.com".to_string(),
            owner: "octo".to_string(),
            name: "widgets".to_string(),
        }
    }

    #[test]
    fn a_second_look_at_the_same_item_skips_the_spinner() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let cwd = PathBuf::from("C:/Workspace/widgets");
        app.github_repositories
            .insert(cwd.clone(), Some(repository()));
        app.store_github_item(repository(), cached_pull(7, "2026-01-02T00:00:00Z"));

        app.start_github_request(cwd, 7);

        // The whole point: no Loading screen on the way back to something the
        // user just looked at.
        let inspector = app.github_inspector.as_ref().unwrap();
        assert!(matches!(inspector.screen, GithubInspectorScreen::Ready(_)));
        assert_eq!(inspector.ready_item().unwrap().common().number, 7);
    }

    #[test]
    fn an_unchanged_revalidation_leaves_the_open_item_alone() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let cwd = PathBuf::from("C:/Workspace/widgets");
        app.github_repositories
            .insert(cwd.clone(), Some(repository()));
        let item = cached_pull(7, "2026-01-02T00:00:00Z");
        app.github_inspector = Some(GithubInspector::number_prompt());
        {
            let inspector = app.github_inspector.as_mut().unwrap();
            inspector.request_id = 42;
            inspector.request_cwd = Some(cwd);
            inspector.number = Some(7);
            inspector.screen = GithubInspectorScreen::Ready(item.clone());
            inspector.scroll_offsets[0] = 25;
        }

        app.apply_github_result(GithubLoadResult {
            request_id: 42,
            result: Ok(crate::github::FetchedItem {
                repository: repository(),
                item,
                discussion_checked: true,
            }),
            lookup_kind: crate::github::GithubLookupKind::IssueOrPullRequest,
            revalidation: true,
            reference_generation: None,
        });

        // Replacing an identical item would throw away where the user had
        // scrolled to.
        assert_eq!(app.github_inspector.as_ref().unwrap().scroll_offsets[0], 25);
    }

    #[test]
    fn a_revalidation_that_moved_on_replaces_what_is_shown() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let cwd = PathBuf::from("C:/Workspace/widgets");
        app.github_repositories
            .insert(cwd.clone(), Some(repository()));
        app.github_inspector = Some(GithubInspector::number_prompt());
        {
            let inspector = app.github_inspector.as_mut().unwrap();
            inspector.request_id = 42;
            inspector.request_cwd = Some(cwd);
            inspector.number = Some(7);
            inspector.screen = GithubInspectorScreen::Ready(cached_pull(7, "2026-01-02T00:00:00Z"));
        }

        let mut newer = cached_pull(7, "2026-03-03T00:00:00Z");
        if let GithubItem::PullRequest(pull) = &mut newer {
            pull.common.title = "Reworked".to_string();
        }
        app.apply_github_result(GithubLoadResult {
            request_id: 42,
            result: Ok(crate::github::FetchedItem {
                repository: repository(),
                item: newer,
                discussion_checked: true,
            }),
            lookup_kind: crate::github::GithubLookupKind::IssueOrPullRequest,
            revalidation: true,
            reference_generation: None,
        });

        let shown = app.github_inspector.as_ref().unwrap();
        assert_eq!(shown.ready_item().unwrap().common().title, "Reworked");
    }

    #[test]
    fn a_failed_background_check_keeps_the_copy_on_screen() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.github_inspector = Some(GithubInspector::number_prompt());
        {
            let inspector = app.github_inspector.as_mut().unwrap();
            inspector.request_id = 42;
            inspector.screen = GithubInspectorScreen::Ready(cached_pull(7, "2026-01-02T00:00:00Z"));
        }

        app.apply_github_result(GithubLoadResult {
            request_id: 42,
            result: Err(crate::github::GithubError {
                kind: crate::github::GithubErrorKind::Cli,
                message: "network is down".to_string(),
            }),
            lookup_kind: crate::github::GithubLookupKind::IssueOrPullRequest,
            revalidation: true,
            reference_generation: None,
        });

        // The user did not ask for the refresh and cannot act on its failure.
        let inspector = app.github_inspector.as_ref().unwrap();
        assert!(
            inspector.ready_item().is_some(),
            "item was replaced by an error"
        );
    }

    #[test]
    fn a_failed_first_load_is_reported() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.github_inspector = Some(GithubInspector::number_prompt());
        app.github_inspector.as_mut().unwrap().request_id = 42;

        app.apply_github_result(GithubLoadResult {
            request_id: 42,
            result: Err(crate::github::GithubError {
                kind: crate::github::GithubErrorKind::NotFound,
                message: "no such item".to_string(),
            }),
            lookup_kind: crate::github::GithubLookupKind::IssueOrPullRequest,
            revalidation: false,
            reference_generation: None,
        });

        let screen = &app.github_inspector.as_ref().unwrap().screen;
        assert!(
            matches!(screen, GithubInspectorScreen::Error(message) if message.contains("no such item"))
        );
    }

    #[test]
    fn the_cache_keeps_only_the_most_recent_items() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        for number in 1..=(GITHUB_CACHE_LIMIT as u64 + 3) {
            app.store_github_item(repository(), cached_pull(number, "2026-01-01T00:00:00Z"));
        }

        assert_eq!(app.github_cache.len(), GITHUB_CACHE_LIMIT);
        // The oldest are dropped, not the newest.
        assert!(app.github_cache.iter().all(|entry| entry.number > 3));
    }

    #[test]
    fn reopening_an_item_refreshes_its_place_in_the_cache() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.store_github_item(repository(), cached_pull(1, "2026-01-01T00:00:00Z"));
        app.store_github_item(repository(), cached_pull(2, "2026-01-01T00:00:00Z"));
        app.store_github_item(repository(), cached_pull(1, "2026-02-01T00:00:00Z"));

        // Storing twice must update in place rather than keep two copies.
        assert_eq!(app.github_cache.len(), 2);
        assert_eq!(app.github_cache.last().unwrap().number, 1);
    }

    #[test]
    fn retrying_bypasses_the_cached_copy() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let cwd = PathBuf::from("C:/Workspace/widgets");
        app.github_repositories
            .insert(cwd.clone(), Some(repository()));
        app.store_github_item(repository(), cached_pull(7, "2026-01-02T00:00:00Z"));
        app.github_inspector = Some(GithubInspector::number_prompt());
        {
            let inspector = app.github_inspector.as_mut().unwrap();
            inspector.request_cwd = Some(cwd.clone());
            inspector.number = Some(7);
        }

        app.retry_github_request();

        // Handing back the copy the user is trying to get away from would make
        // the retry key do nothing.
        assert!(app
            .cached_github_item(&cwd, 7, crate::github::GithubLookupKind::IssueOrPullRequest)
            .is_none());
    }

    #[test]
    fn diffs_are_only_requested_for_a_pull_request_that_lacks_them() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let cwd = PathBuf::from("C:/Workspace/widgets");
        app.github_repositories
            .insert(cwd.clone(), Some(repository()));
        app.github_inspector = Some(GithubInspector::number_prompt());
        {
            let inspector = app.github_inspector.as_mut().unwrap();
            inspector.request_cwd = Some(cwd);
            inspector.number = Some(7);
            inspector.screen = GithubInspectorScreen::Ready(cached_pull(7, "2026-01-02T00:00:00Z"));
        }

        app.ensure_github_patches();
        assert!(
            app.github_patches_loading(),
            "diffs should have been requested"
        );

        // Already loaded: opening the tab again must not refetch.
        app.cancel_github_patches();
        if let Some(GithubItem::PullRequest(pull)) =
            app.github_inspector
                .as_mut()
                .and_then(|inspector| match &mut inspector.screen {
                    GithubInspectorScreen::Ready(item) => Some(item),
                    _ => None,
                })
        {
            pull.patches_loaded = true;
        }
        app.ensure_github_patches();
        assert!(!app.github_patches_loading());
    }

    #[test]
    fn arriving_patches_invalidate_the_rendered_diff_cache() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.github_inspector = Some(GithubInspector::number_prompt());
        {
            let inspector = app.github_inspector.as_mut().unwrap();
            inspector.request_id = 42;
            inspector.screen = GithubInspectorScreen::Ready(cached_pull(7, "2026-01-02T00:00:00Z"));
            inspector.diff_render_cache = Some(DiffRenderCache {
                file_index: 0,
                line_count: 1,
                max_width: 10,
                lines: vec![Line::from("old render")],
            });
        }
        let (sender, receiver) = mpsc::channel();
        app.github_patch_receiver = Some(receiver);
        sender
            .send(GithubPatchResult {
                request_id: 42,
                result: Ok(vec![(
                    "src/lib.rs".to_string(),
                    Some("@@ -1 +1 @@\n-old\n+new".to_string()),
                )]),
            })
            .unwrap();

        app.poll_github_patches();

        assert!(app
            .github_inspector
            .as_ref()
            .unwrap()
            .diff_render_cache
            .is_none());
    }

    #[test]
    fn requested_update_check_starts_install_and_prepares_restart() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let (tx, rx) = mpsc::channel();
        app.update_receiver = Some(rx);
        app.update_check_requested = true;
        tx.send(Ok(Some(UpdateInfo {
            current_version: "0.9.0".to_string(),
            latest_version: "0.10.0".to_string(),
        })))
        .unwrap();

        app.poll_update();

        assert_eq!(app.update_install_requested_for.as_deref(), Some("0.10.0"));
        assert!(!app.should_quit);
        assert!(app.update_info.is_some());
        assert!(!app.update_check_requested);
        assert!(app.update_receiver.is_none());
        assert_eq!(
            app.restart_after_update,
            Some(UpdateRestartRequest::default())
        );
    }

    #[test]
    fn requested_update_check_reports_when_current() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        let (tx, rx) = mpsc::channel();
        app.update_receiver = Some(rx);
        app.update_check_requested = true;
        tx.send(Ok(None)).unwrap();

        app.poll_update();

        assert_eq!(app.status_message.as_deref(), Some("No update available"));
        assert!(!app.update_check_requested);
        assert!(app.update_receiver.is_none());
    }

    #[test]
    fn running_embedded_terminal_requires_update_restart_confirmation() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.terminal
            .activate(
                "terminal-session".to_string(),
                "Build shell".to_string(),
                directory.path().to_string_lossy().to_string(),
                &app.config.terminal,
            )
            .unwrap();
        app.update_info = Some(UpdateInfo {
            current_version: "0.9.0".to_string(),
            latest_version: "0.10.0".to_string(),
        });

        app.request_update();

        assert!(app.confirm_update_restart);
        assert!(app.update_install_requested_for.is_none());
        assert_eq!(app.update_restart_titles(), ["Build shell"]);
        let _ = app.terminal.shutdown();
    }

    #[test]
    fn restarted_embedded_terminal_requires_fresh_update_confirmation() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = App::new(Vec::new(), UserConfig::default());
        let activate = |app: &mut App| {
            app.terminal
                .activate(
                    "terminal-session".to_string(),
                    "Build shell".to_string(),
                    directory.path().to_string_lossy().to_string(),
                    &app.config.terminal,
                )
                .unwrap();
        };
        activate(&mut app);
        app.update_info = Some(UpdateInfo {
            current_version: "0.9.0".to_string(),
            latest_version: "0.10.0".to_string(),
        });
        app.request_update();
        app.confirm_update_and_restart();

        app.terminal.exit_active_for_test().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while app.terminal.stopped_session_ids().is_empty() && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        activate(&mut app);
        app.installed_update_version = Some("0.10.0".to_string());

        assert!(app.update_restart_ready());
        assert!(!app.validate_update_restart_sessions());
        assert!(app.confirm_update_restart);
        let _ = app.terminal.shutdown();
    }

    #[test]
    fn completed_explicit_install_is_ready_to_restart() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.update_info = Some(UpdateInfo {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            latest_version: "99.0.0".to_string(),
        });
        app.request_update();
        let (sender, receiver) = mpsc::channel();
        app.update_install_receiver = Some(receiver);
        sender
            .send(Ok(UpdateInstallOutcome::Installed("99.0.0".to_string())))
            .unwrap();

        app.poll_update();

        assert_eq!(app.installed_update_version.as_deref(), Some("99.0.0"));
        assert!(app.update_info.is_none());
        assert!(!app.should_quit);
        assert!(app.should_resume.is_none());
        assert!(app.update_restart_ready());
        assert!(app
            .status_message
            .as_deref()
            .unwrap()
            .contains("restarting CST"));
    }

    #[test]
    fn exit_uses_a_bounded_notification_drain_and_stops_new_enqueues() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.disable_config_persistence();
        app.notification_pending = 1;

        assert!(app.exit_waits_for_notifications());
        assert!(app
            .status_message
            .as_deref()
            .unwrap()
            .contains("final phone notification"));

        app.config.notifications.enabled = true;
        app.config.notifications.topic = "private_topic".to_string();
        app.enqueue_notification(NotificationKind::Ready, "Late event".to_string(), None);
        assert!(
            app.notification_requests.is_empty(),
            "draining rejects events that were not already accepted"
        );

        app.cancel_notification_drain();
        app.enqueue_notification(NotificationKind::Ready, "Recovered event".to_string(), None);
        assert_eq!(
            app.notification_requests.len(),
            1,
            "notifications resume when an exit request is abandoned"
        );

        assert!(app.exit_waits_for_notifications());
        app.notification_drain_started = Some(Instant::now() - Duration::from_secs(3));
        assert!(!app.exit_waits_for_notifications());
    }

    #[test]
    fn abandoned_update_restart_reenables_notifications() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.disable_config_persistence();
        app.notification_pending = 1;
        assert!(app.exit_waits_for_notifications());
        assert!(app.notification_drain_started.is_some());

        app.cancel_update_restart_after_failure("restart postponed");

        assert!(app.notification_drain_started.is_none());
    }

    #[test]
    fn finalized_restart_keeps_only_panes_cst_actually_terminated() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.restart_after_update = Some(UpdateRestartRequest {
            panes: vec![
                UpdateRestartPane {
                    pane_id: Some(1),
                    copilot_running: true,
                    terminal_generation: None,
                    session_id: "finished-naturally".to_string(),
                    cwd: PathBuf::from("one"),
                    title: "One".to_string(),
                },
                UpdateRestartPane {
                    pane_id: Some(2),
                    copilot_running: true,
                    terminal_generation: None,
                    session_id: "terminated-by-cst".to_string(),
                    cwd: PathBuf::from("two"),
                    title: "Two".to_string(),
                },
            ],
            focused_session_id: Some("finished-naturally".to_string()),
            windows: Vec::new(),
        });

        app.retain_terminated_restart_panes(&[2]);

        let request = app.restart_after_update.unwrap();
        assert_eq!(request.panes.len(), 1);
        assert_eq!(request.panes[0].session_id, "terminated-by-cst");
        assert_eq!(
            request.focused_session_id.as_deref(),
            Some("terminated-by-cst")
        );
    }

    #[test]
    fn update_restart_waits_for_open_editing_flows() {
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.restart_after_update = Some(UpdateRestartRequest::default());
        app.installed_update_version = Some("99.0.0".to_string());
        app.mode = Mode::Settings;

        assert!(app.update_restart_ready());
        assert!(app.update_restart_deferred_by_editor());
        app.note_deferred_update_restart();
        assert!(app
            .status_message
            .as_deref()
            .unwrap()
            .contains("close the current editor"));

        app.mode = Mode::Normal;
        assert!(!app.update_restart_deferred_by_editor());

        app.workspace_focus = WorkspaceFocus::Scratchpad;
        assert!(app.update_restart_deferred_by_editor());
    }

    #[test]
    fn every_work_cycle_refreshes_the_context_offset_even_when_detailed_is_disabled() {
        let temp = tempfile::tempdir().unwrap();
        let events = temp
            .path()
            .join("session-state")
            .join("session")
            .join("events.jsonl");
        std::fs::create_dir_all(events.parent().unwrap()).unwrap();
        std::fs::write(&events, "old").unwrap();
        let mut app = App::new(Vec::new(), UserConfig::default());
        app.copilot_home = temp.path().to_path_buf();
        app.config.notifications.enabled = true;
        app.config.ntfy_verbose = true;
        app.begin_notification_cycle("session");
        assert_eq!(
            app.notification_cycle_offsets.get("session"),
            Some(&3),
            "the first cycle starts after existing events"
        );

        std::fs::write(&events, "old-new").unwrap();
        app.config.ntfy_verbose = false;
        app.begin_notification_cycle("session");
        assert_eq!(
            app.notification_cycle_offsets.get("session"),
            Some(&7),
            "a later detailed-mode change cannot reuse the previous cycle"
        );
    }
}
