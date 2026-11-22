use crate::app::iced::event::listen_raw;
use crate::subscriptions::launcher;
use crate::{components, fl};
use clap::Parser;
use cosmic::app::{Core, CosmicFlags, Settings, Task};
use cosmic::cctk::sctk;
use cosmic::cctk::sctk::shell::wlr_layer;
use cosmic::dbus_activation::Details;
use cosmic::iced::alignment::{Horizontal, Vertical};
use cosmic::iced::core::text::{Ellipsize, EllipsizeHeightLimit};
use cosmic::iced::event::Status;
use cosmic::iced::event::wayland::OverlapNotifyEvent;
use cosmic::iced::id::Id;
use cosmic::iced::keyboard::key::Named;
use cosmic::iced::platform_specific::runtime::wayland::layer_surface::SctkLayerSurfaceSettings;
use cosmic::iced::platform_specific::runtime::wayland::popup::{SctkPopupSettings, SctkPositioner};
use cosmic::iced::platform_specific::shell::commands::activation::request_token;
use cosmic::iced::platform_specific::shell::commands::layer_surface::{
    Anchor, KeyboardInteractivity, destroy_layer_surface, set_margin,
};
use cosmic::iced::platform_specific::shell::commands::{self};
use cosmic::iced::platform_specific::shell::wayland::commands::overlap_notify::overlap_notify;
use cosmic::iced::runtime::core::event::wayland::{LayerEvent, OutputEvent};
use cosmic::iced::runtime::core::event::{PlatformSpecific, wayland};
use cosmic::iced::runtime::core::layout::Limits;
use cosmic::iced::runtime::core::window::{Event as WindowEvent, Id as SurfaceId};
use cosmic::iced::runtime::platform_specific::wayland::CornerRadius;
use cosmic::iced::runtime::platform_specific::wayland::layer_surface::IcedMargin;
use cosmic::iced::runtime::{Action, platform_specific, task};
use cosmic::iced::widget::scrollable::RelativeOffset;
use cosmic::iced::widget::{Column, column, container, operation, row};
use cosmic::iced::{
    self, Border, Length, Padding, Point, Rectangle, Shadow, Size, Subscription, window,
};
use cosmic::surface::action::{LiveSettings, app_layer_shell, simple_layer_shell};
use cosmic::theme::{self, Button, Container};
use cosmic::widget::icon::IconFallback;
use cosmic::widget::space::{horizontal as horizontal_space, vertical as vertical_space};
use cosmic::widget::text_input::{self, StyleSheet as TextInputStyleSheet};
use cosmic::widget::{autosize, button, divider, icon, id_container, mouse_area, scrollable, text};
use cosmic::{Application, Element, keyboard_nav};
use cosmic_launch::gpu;
use iced::keyboard::{Key, Modifiers};
use iced::{Alignment, Color};
use pop_launcher::{ContextOption, GpuPreference, IconSource, SearchResult};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fmt::Display;
use std::path::Path;
use std::rc::Rc;
use std::str::FromStr;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Instant;
use tokio::sync::mpsc;
use tracing::{debug, error, info};

/// Shared zbus session connection for reuse
pub static SHARED_ZBUS_SESSION: OnceLock<Option<zbus::Connection>> = OnceLock::new();

static AUTOSIZE_ID: LazyLock<Id> = LazyLock::new(|| Id::new("autosize"));
static MAIN_ID: LazyLock<Id> = LazyLock::new(|| Id::new("main"));
static INPUT_ID: LazyLock<Id> = LazyLock::new(|| Id::new("input_id"));
static SCROLLABLE: LazyLock<Id> = LazyLock::new(|| Id::new("scrollable"));

pub(crate) static MENU_ID: LazyLock<SurfaceId> = LazyLock::new(SurfaceId::unique);
const SCROLL_MIN: usize = 8;

#[derive(Parser, Debug, Serialize, Deserialize, Clone)]
#[command(author, version, about, long_about = None)]
#[command(propagate_version = true)]
pub struct Args {
    #[clap(subcommand)]
    pub subcommand: Option<LauncherTasks>,
}

#[derive(Debug, Serialize, Deserialize, Clone, clap::Subcommand)]
pub enum LauncherTasks {
    #[clap(about = "Toggle the launcher and switch to the alt-tab view")]
    AltTab,
    #[clap(about = "Toggle the launcher and switch to the alt-tab view")]
    ShiftAltTab,
    #[clap(about = "Start the launcher with an input")]
    Input { input: Option<String> },
    #[clap(about = "Close the launcher if open")]
    Close,
}

impl Display for LauncherTasks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", serde_json::ser::to_string(self).unwrap())
    }
}

impl FromStr for LauncherTasks {
    type Err = serde_json::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        serde_json::de::from_str(s)
    }
}

impl CosmicFlags for Args {
    type SubCommand = LauncherTasks;
    type Args = Vec<String>;

    fn action(&self) -> Option<&LauncherTasks> {
        self.subcommand.as_ref()
    }
}

pub fn run() -> cosmic::iced::Result {
    let args = Args::parse();
    cosmic::app::run_single_instance::<CosmicLauncher>(
        Settings::default()
            .antialiasing(true)
            .client_decorations(true)
            .debug(false)
            .default_text_size(16.0)
            .scale_factor(1.0)
            .no_main_window(true)
            .exit_on_close(false),
        args,
    )
}

pub fn menu_button<'a, Message: Clone + 'a>(
    content: impl Into<Element<'a, Message>>,
) -> cosmic::widget::Button<'a, Message> {
    button::custom(content)
        .class(Button::AppletMenu)
        .padding(menu_control_padding())
        .width(Length::Fill)
}

pub fn menu_control_padding() -> Padding {
    let theme = cosmic::theme::active();
    let cosmic = theme.cosmic();
    [cosmic.space_xxs(), cosmic.space_m()].into()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfaceState {
    Visible,
    Hidden,
    WaitingToBeShown,
}

#[derive(Clone, Default)]
enum SwitchInput {
    #[default]
    Legacy,
    Ordered {
        // The seat can release Alt before the window list arrives.
        held: Option<String>,
        waiting_for_results: bool,
        taking_over: bool,
    },
    Dismissed(String),
}

#[derive(Clone)]
pub struct CosmicLauncher {
    core: Core,
    input_value: String,
    surface_state: SurfaceState,
    launcher_items: Vec<SearchResult>,
    launcher_item_icon_handles: Vec<Option<cosmic::widget::icon::Handle>>,
    tx: Option<mpsc::Sender<launcher::Request>>,
    menu: Option<(u32, Vec<ContextOption>)>,
    cursor_position: Option<Point<f32>>,
    focused: usize,
    last_hide: Instant,
    alt_tab: bool,
    alt_tab_released: bool,
    switch_input: SwitchInput,
    warming_window_list: bool,
    searched_text: bool,
    window_id: window::Id,
    queue: VecDeque<Message>,
    result_ids: Vec<Id>,
    overlap: HashMap<String, Rectangle>,
    margin: f32,
    height: f32,
    needs_clear: bool,
    hand_over: String,
    dummy_id: Option<window::Id>,
    gpus: Option<Arc<[gpu::Descriptor]>>,
}

#[derive(Debug, Clone)]
pub enum Message {
    InputChanged(String),
    Backspace,
    TabPress,
    CompleteFocusedId(Id),
    Activate(Option<usize>),
    Context(usize),
    MenuButton(u32, u32),
    CloseContextMenu,
    CursorMoved(Point<f32>),
    Hide,
    LauncherEvent(launcher::Event),
    Layer(LayerEvent, window::Id),
    Output(OutputEvent),
    KeyboardNav(keyboard_nav::Action),
    ActivationToken(
        Arc<cosmic::desktop::DesktopEntryData>,
        Option<String>,
        Option<String>,
        GpuPreference,
    ),
    AltTab,
    ShiftAltTab,
    Opened(Size, window::Id),
    AltRelease,
    CommitSwitch,
    CancelSwitch,
    Escape(window::Id),
    ActivateRow(window::Id, usize),
    Overlap(OverlapNotifyEvent),
}

impl CosmicLauncher {
    fn request(&mut self, r: launcher::Request) {
        if !self.alt_tab && matches!(&r, launcher::Request::Search(query) if !query.is_empty()) {
            self.searched_text = true;
        }
        debug!("request: {:?}", r);
        if let Some(tx) = &self.tx {
            if let Err(e) = tx.blocking_send(r) {
                error!("tx: {e}");
            }
        } else {
            info!("tx not found");
        }
    }

    fn create_dummy_layer_surface(&mut self) -> Task<Message> {
        self.needs_clear = true;
        let id = window::Id::unique();
        self.dummy_id = Some(id);
        Task::batch(vec![
            cosmic::surface::surface_task(simple_layer_shell::<Message>(
                || LiveSettings {
                    padding: Some(IcedMargin::default()),
                    corners: Some(CornerRadius::default()),
                    blur: Some(false),
                },
                move || {
                    SctkLayerSurfaceSettings {
                        id,
                        layer: wlr_layer::Layer::Bottom,
                        keyboard_interactivity: wlr_layer::KeyboardInteractivity::None,
                        input_zone: Some(Vec::new()),
                        anchor: wlr_layer::Anchor::TOP,
                        output:
                            cosmic::iced::runtime::platform_specific::wayland::layer_surface::IcedOutput::Active,
                        namespace: "cosmic_launcher_dummy".into(),
                        margin: IcedMargin::default(),
                        size: Some((Some(200), Some(200))),
                        exclusive_zone: -1,
                        size_limits: Limits::NONE,
                    }
                },
                None::<fn() -> Element<'static, cosmic::Action<Message>>>,
            )),
            self.handle_overlap(),
            overlap_notify(id, true),
        ])
    }

    fn show(&mut self) -> Task<Message> {
        self.surface_state = SurfaceState::Visible;
        cosmic::surface::surface_task(app_layer_shell(
            |_: &CosmicLauncher| LiveSettings {
                padding: None,
                corners: None,
                blur: None,
            },
            move |app: &mut CosmicLauncher| SctkLayerSurfaceSettings {
                id: app.window_id,
                keyboard_interactivity: KeyboardInteractivity::Exclusive,
                anchor: Anchor::TOP,
                margin: app.layer_margin(),
                namespace: "launcher".into(),
                size: None,
                size_limits: Limits::NONE.min_width(1.0).min_height(1.0).max_width(600.0),
                exclusive_zone: -1,
                ..Default::default()
            },
            None,
        ))
        .chain(self.handle_overlap())
    }

    fn hide(&mut self) -> Task<Message> {
        if let SwitchInput::Ordered { held, .. } = &mut self.switch_input {
            self.switch_input = held
                .take()
                .map_or(SwitchInput::Legacy, SwitchInput::Dismissed);
        }
        self.input_value.clear();
        self.focused = 0;
        self.alt_tab = false;
        self.alt_tab_released = false;
        self.queue.clear();
        self.hand_over.clear();

        self.request(launcher::Request::Close);

        let mut tasks = Vec::new();

        if self.surface_state == SurfaceState::Visible {
            tasks.push(destroy_layer_surface(self.window_id));
            self.window_id = SurfaceId::unique();
            if self.menu.take().is_some() {
                tasks.push(commands::popup::destroy_popup(*MENU_ID));
            }
        }

        self.surface_state = SurfaceState::Hidden;

        Task::batch(tasks)
    }

    fn start_switch_search(&mut self) {
        self.alt_tab = true;
        if self.surface_state == SurfaceState::Hidden {
            self.surface_state = SurfaceState::WaitingToBeShown;
        }
        if !self.warming_window_list {
            self.request(launcher::Request::Search(String::new()));
        }
    }

    fn switch_input(&mut self, action: &str, seat: &str) -> Option<Task<Message>> {
        let event = match action {
            r#""AltTab""# => Message::AltTab,
            r#""ShiftAltTab""# => Message::ShiftAltTab,
            r#""SwitcherCommit""# => Message::CommitSwitch,
            r#""SwitcherCancel""# => Message::CancelSwitch,
            _ => return None,
        };
        let terminal = matches!(event, Message::CommitSwitch | Message::CancelSwitch);
        match &self.switch_input {
            SwitchInput::Dismissed(owner) if owner == seat => {
                if terminal {
                    self.switch_input = SwitchInput::Legacy;
                }
                return Some(Task::none());
            }
            SwitchInput::Ordered { .. } => {}
            _ => {
                if terminal {
                    return Some(Task::none());
                }
                // A text search can finish after its chooser closes.
                let searched_text = std::mem::take(&mut self.searched_text);
                let taking_over = searched_text || self.surface_state != SurfaceState::Hidden;
                self.switch_input = SwitchInput::Ordered {
                    held: None,
                    waiting_for_results: true,
                    taking_over,
                };
                self.queue.clear();
                self.focused = 0;
                self.start_switch_search();
            }
        }

        let SwitchInput::Ordered {
            held,
            waiting_for_results,
            ..
        } = &mut self.switch_input
        else {
            unreachable!()
        };
        if held.as_deref().is_some_and(|owner| owner != seat) || (terminal && held.is_none()) {
            return Some(Task::none());
        }
        *held = (!terminal).then(|| seat.to_owned());
        if !*waiting_for_results {
            return Some(self.update(event));
        }
        if self.queue.len() >= 256 {
            tracing::warn!("Cancelling stalled window switcher");
            return Some(self.hide());
        }
        self.queue.push_back(event);
        Some(Task::none())
    }

    fn focus_next(&mut self) {
        if self.launcher_items.is_empty() {
            return;
        }
        self.focused = (self.focused + 1) % self.launcher_items.len();
    }

    fn focus_previous(&mut self) {
        if self.launcher_items.is_empty() {
            return;
        }
        self.focused = (self.focused + self.launcher_items.len() - 1) % self.launcher_items.len();
    }

    fn handle_overlap(&mut self) -> Task<Message> {
        let mid_height = self.height / 2.;
        self.margin = 0.;

        for o in self.overlap.values() {
            if self.margin + mid_height < o.y
                || self.margin > o.y + o.height
                || mid_height < o.y + o.height / 2.0
            {
                continue;
            }
            self.margin = o.y + o.height;
        }
        let mut cmds = Vec::with_capacity(2);
        cmds.push(set_margin::<()>(self.window_id, self.layer_margin().top, 0, 0, 0).discard());
        cmds.push(
            if self.core.system_theme().cosmic().frosted_system_interface {
                task::effect(Action::PlatformSpecific(
                    platform_specific::Action::Wayland(
                        cosmic::iced::runtime::platform_specific::wayland::Action::BlurSurface(
                            self.window_id,
                            Some(vec![Rectangle {
                                x: 0.,
                                y: 0.,
                                width: f32::MAX,
                                height: f32::MAX,
                            }]),
                        ),
                    ),
                ))
            } else {
                task::effect(Action::PlatformSpecific(
                    platform_specific::Action::Wayland(
                        cosmic::iced::runtime::platform_specific::wayland::Action::BlurSurface(
                            self.window_id,
                            None,
                        ),
                    ),
                ))
            },
        );
        Task::batch(cmds)
    }

    fn layer_margin(&self) -> IcedMargin {
        IcedMargin {
            #[allow(clippy::cast_possible_truncation)]
            top: self.margin as i32 + 16,
            ..Default::default()
        }
    }
}

fn alt_tab_modifier_is_released(modifiers: Modifiers) -> bool {
    !modifiers.alt() && !modifiers.logo() && !modifiers.control()
}

impl cosmic::Application for CosmicLauncher {
    type Message = Message;
    type Executor = cosmic::executor::single::Executor;
    type Flags = Args;
    const APP_ID: &'static str = "com.system76.CosmicLauncher";

    fn init(mut core: Core, _flags: Args) -> (Self, Task<Message>) {
        let gpus = futures::executor::block_on(async {
            // Initialize dbus connections for shared reuse.
            let (session, system) =
                futures::future::join(zbus::Connection::session(), zbus::Connection::system())
                    .await;

            // Get a list of available GPUs.
            let mut gpus: Option<Arc<[gpu::Descriptor]>> = None;
            if let Ok(conn) = system.as_ref() {
                gpus = cosmic_launch::gpu::enumerate(conn)
                    .await
                    .map(|iter| Arc::from(iter.collect::<Vec<_>>()));
            }

            _ = SHARED_ZBUS_SESSION.set(session.ok());

            gpus
        });

        core.set_app_type(cosmic::core::AppType::System);

        core.set_keyboard_nav(false);

        let mut app = CosmicLauncher {
            core,
            gpus,
            input_value: String::new(),
            surface_state: SurfaceState::Hidden,
            launcher_items: Vec::new(),
            launcher_item_icon_handles: Vec::new(),
            tx: None,
            menu: None,
            cursor_position: None,
            focused: 0,
            last_hide: Instant::now(),
            alt_tab: false,
            alt_tab_released: false,
            switch_input: SwitchInput::Legacy,
            warming_window_list: false,
            searched_text: false,
            window_id: SurfaceId::unique(),
            queue: VecDeque::new(),
            result_ids: (0..10)
                .map(|id| Id::new(id.to_string()))
                .collect::<Vec<_>>(),
            margin: 0.,
            overlap: HashMap::new(),
            height: 800.,
            needs_clear: false,
            hand_over: String::default(),
            dummy_id: None,
        };
        let task = app.create_dummy_layer_surface();
        app.needs_clear = false;
        (app, task)
    }

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    #[allow(clippy::too_many_lines)]
    fn update(&mut self, message: Message) -> Task<Self::Message> {
        match message {
            Message::InputChanged(value) => {
                self.input_value.clone_from(&value);
                self.focused = 0;
                self.request(launcher::Request::Search(value));
                return operation::snap_to(SCROLLABLE.clone(), RelativeOffset::START);
            }
            Message::Backspace => {
                self.input_value.pop();
                self.focused = 0;
                self.request(launcher::Request::Search(self.input_value.clone()));
                return operation::snap_to(SCROLLABLE.clone(), RelativeOffset::START);
            }
            Message::TabPress if !self.alt_tab => {
                let focused = self.focused;
                self.focused = 0;
                return cosmic::task::message(cosmic::Action::App(
                    Self::Message::CompleteFocusedId(self.result_ids[focused].clone()),
                ));
            }
            Message::TabPress => {}
            Message::CompleteFocusedId(id) => {
                let i = self
                    .result_ids
                    .iter()
                    .position(|res_id| res_id == &id)
                    .unwrap_or_default();

                if let Some(id) = self.launcher_items.get(i).map(|res| res.id) {
                    self.request(launcher::Request::Complete(id));
                }
            }
            Message::ActivateRow(surface, index) => {
                if self.window_id == surface
                    && self.surface_state == SurfaceState::Visible
                    && !matches!(
                        self.switch_input,
                        SwitchInput::Ordered {
                            waiting_for_results: true,
                            ..
                        }
                    )
                {
                    return self.update(Message::Activate(Some(index)));
                }
            }
            Message::Escape(surface) => {
                if surface == self.window_id
                    && !matches!(self.switch_input, SwitchInput::Ordered { .. })
                {
                    return self.update(Message::Hide);
                }
            }
            Message::Activate(i) => {
                let alt_tab = self.alt_tab;
                if let Some(item) = self.launcher_items.get(i.unwrap_or(self.focused)) {
                    self.request(launcher::Request::Activate(item.id));
                    if alt_tab {
                        return self.hide();
                    }
                } else {
                    return self.hide();
                }
            }
            Message::Context(i) => {
                if self.menu.take().is_some() {
                    return commands::popup::destroy_popup(*MENU_ID);
                }

                if let Some(item) = self.launcher_items.get(i) {
                    self.request(launcher::Request::Context(item.id));
                }
            }
            Message::CursorMoved(pos) => {
                self.cursor_position = Some(pos);
            }
            Message::MenuButton(i, context) => {
                self.request(launcher::Request::ActivateContext(i, context));

                if self.menu.take().is_some() {
                    return commands::popup::destroy_popup(*MENU_ID);
                }
            }
            Message::Opened(_size, window_id) => {
                let mut tasks = Vec::with_capacity(3);
                if let Some(dummy) = self.dummy_id
                    && dummy == window_id
                {
                    tasks.push(overlap_notify(window_id, true));
                } else if self.dummy_id.is_none() {
                    tasks.push(overlap_notify(self.window_id, true));
                }

                if !self.hand_over.is_empty() {
                    let input = self.hand_over.clone();
                    self.hand_over.clear();
                    tasks.push(self.update(Message::InputChanged(input)));
                }
                return Task::batch(tasks);
            }
            Message::LauncherEvent(e) => match e {
                launcher::Event::Started(tx) => {
                    self.tx.replace(tx);
                    self.warming_window_list = self.surface_state == SurfaceState::Hidden;
                    self.request(launcher::Request::Search(self.input_value.clone()));
                }
                launcher::Event::ServiceIsClosed => {
                    self.warming_window_list = false;
                    self.request(launcher::Request::ServiceIsClosed);
                    if matches!(self.switch_input, SwitchInput::Ordered { .. }) {
                        return self.hide();
                    }
                }
                launcher::Event::Response(response) => match response {
                    pop_launcher::Response::Close => {
                        return self.hide();
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    pop_launcher::Response::Context { id, options } => {
                        if options.is_empty() {
                            return Task::none();
                        }

                        self.menu = Some((id, options));
                        let Some(pos) = self.cursor_position.as_ref() else {
                            return Task::none();
                        };
                        let rect = Rectangle {
                            x: pos.x.round() as i32,
                            y: pos.y.round() as i32,
                            width: 1,
                            height: 1,
                        };
                        return commands::popup::get_popup(SctkPopupSettings {
                                    parent: self.window_id,
                                    id: *MENU_ID,
                                    positioner: SctkPositioner {
                                        size: None,
                                        size_limits: Limits::NONE.min_width(1.0).min_height(1.0).max_width(300.0).max_height(800.0),
                                        anchor_rect: rect,
                                        anchor:
                                            sctk::reexports::protocols::xdg::shell::client::xdg_positioner::Anchor::Right,
                                        gravity: sctk::reexports::protocols::xdg::shell::client::xdg_positioner::Gravity::Right,
                                        reactive: true,
                                        ..Default::default()
                                    },
                                    grab: true,
                                    parent_size: None,
                                    close_with_children: false,
                                    input_zone: None,
                                });
                    }
                    pop_launcher::Response::DesktopEntry {
                        path,
                        gpu_preference,
                        action_name,
                    } => {
                        if let Some(entry) = cosmic::desktop::load_desktop_file(&[], path) {
                            let entry = Arc::new(entry);

                            return request_token(
                                Some(String::from(Self::APP_ID)),
                                Some(self.window_id),
                            )
                            .map(move |token| {
                                cosmic::Action::App(Message::ActivationToken(
                                    Arc::clone(&entry),
                                    action_name.clone(),
                                    token,
                                    gpu_preference,
                                ))
                            });
                        }
                    }
                    pop_launcher::Response::Update(mut list) => {
                        let warmup = std::mem::take(&mut self.warming_window_list);
                        if let SwitchInput::Ordered {
                            waiting_for_results,
                            taking_over,
                            ..
                        } = &mut self.switch_input
                        {
                            if warmup || std::mem::take(taking_over) {
                                // Search replies have no query ID. Fetch the window list again
                                // in case this reply came from the previous search.
                                self.request(launcher::Request::Search(String::new()));
                                return Task::none();
                            }
                            *waiting_for_results = false;
                        }
                        if self.alt_tab && list.is_empty() {
                            return self.hide();
                        }
                        if self.alt_tab || self.input_value.is_empty() {
                            list.reverse();
                        }
                        list.sort_by(|a, b| {
                            let a = i32::from(a.window.is_none());
                            let b = i32::from(b.window.is_none());
                            a.cmp(&b)
                        });
                        self.launcher_items.splice(.., list);
                        if self.result_ids.len() < self.launcher_items.len() {
                            self.result_ids.extend(
                                (self.result_ids.len()..self.launcher_items.len())
                                    .map(|id| Id::new((id).to_string()))
                                    .collect::<Vec<_>>(),
                            );
                        }

                        self.launcher_item_icon_handles.clear();
                        self.launcher_item_icon_handles = self
                            .launcher_items
                            .iter()
                            .map(|item| {
                                item.icon.as_ref().map(|icon_source| match icon_source {
                                    // Check if the name is actually a path
                                    IconSource::Name(name) if name.contains('/') => {
                                        let path = Path::new(&**name);
                                        if path.exists() {
                                            icon::from_path(path.into())
                                        } else {
                                            icon::from_name("application-default")
                                                .prefer_svg(true)
                                                .size(64)
                                                .fallback(Some(IconFallback::Names(vec![
                                                    "application-x-executable".into(),
                                                ])))
                                                .handle()
                                        }
                                    }
                                    // Fetch icon by name
                                    IconSource::Name(name) => icon::from_name(&**name)
                                        .prefer_svg(true)
                                        .size(64)
                                        .fallback(Some(IconFallback::Names(vec![
                                            "application-default".into(),
                                            "application-x-executable".into(),
                                        ])))
                                        .handle(),
                                    // By mime
                                    IconSource::Mime(mime) => {
                                        icon::from_name(mime.as_ref().replace('/', "-"))
                                            .prefer_svg(true)
                                            .size(64)
                                            .fallback(Some(IconFallback::Names(vec![
                                                "application-default".into(),
                                                "application-x-executable".into(),
                                            ])))
                                            .handle()
                                    }
                                })
                            })
                            .collect();

                        let mut cmds = Vec::new();

                        while let Some(element) = self.queue.pop_front() {
                            let terminal =
                                matches!(element, Message::CommitSwitch | Message::CancelSwitch);
                            cmds.push(self.update(element));
                            if terminal {
                                return Task::batch(cmds);
                            }
                        }

                        if self.alt_tab_released {
                            cmds.push(self.update(Message::Activate(None)));
                        } else if self.surface_state == SurfaceState::WaitingToBeShown {
                            cmds.push(self.show());
                        }
                        return Task::batch(cmds);
                    }
                    pop_launcher::Response::Fill(s) => {
                        self.input_value = s;
                        self.request(launcher::Request::Search(self.input_value.clone()));
                    }
                },
            },
            Message::Layer(LayerEvent::Done, id) if self.dummy_id == Some(id) => {
                self.dummy_id = None;
            }
            Message::Output(event) => {
                if matches!(event, OutputEvent::Created(_) | OutputEvent::InfoUpdate(_))
                    && self.dummy_id.is_none()
                {
                    return self.create_dummy_layer_surface();
                }
            }
            Message::Layer(_, id) if id != self.window_id => {}
            Message::Layer(e, _) => match e {
                LayerEvent::Focused | LayerEvent::Done => {}
                LayerEvent::Unfocused => {
                    self.last_hide = Instant::now();
                    return self.hide();
                }
            },
            Message::Overlap(overlap_notify_event) => match overlap_notify_event {
                OverlapNotifyEvent::OverlapLayerAdd {
                    identifier,
                    namespace,
                    logical_rect,
                    exclusive,
                    ..
                } => {
                    if self.needs_clear {
                        self.needs_clear = false;
                        self.overlap.clear();
                    }
                    if exclusive > 0 || namespace == "Dock" || namespace == "Panel" {
                        self.overlap.insert(identifier, logical_rect);
                    }
                    return self.handle_overlap();
                }
                OverlapNotifyEvent::OverlapLayerRemove { identifier } => {
                    self.overlap.remove(&identifier);
                    return self.handle_overlap();
                }
                _ => {}
            },
            Message::CloseContextMenu => {
                if self.menu.take().is_some() {
                    return commands::popup::destroy_popup(*MENU_ID);
                }
            }
            Message::Hide => {
                if self.menu.take().is_some() {
                    return commands::popup::destroy_popup(*MENU_ID);
                }
                return self.hide();
            }
            Message::KeyboardNav(e) => {
                match e {
                    keyboard_nav::Action::FocusNext => {
                        self.focus_next();
                        // TODO ideally we could use an operation to scroll exactly to a specific widget.
                        return operation::snap_to(
                            SCROLLABLE.clone(),
                            RelativeOffset {
                                x: None,
                                y: Some(
                                    (self.focused as f32
                                        / (self.launcher_items.len() as f32 - 1.).max(1.))
                                    .max(0.0),
                                ),
                            },
                        );
                    }
                    keyboard_nav::Action::FocusPrevious => {
                        self.focus_previous();
                        return operation::snap_to(
                            SCROLLABLE.clone(),
                            RelativeOffset {
                                x: None,
                                y: Some(
                                    (self.focused as f32
                                        / (self.launcher_items.len() as f32 - 1.).max(1.))
                                    .max(0.0),
                                ),
                            },
                        );
                    }
                    keyboard_nav::Action::Escape => {
                        self.input_value.clear();
                        self.request(launcher::Request::Search(String::new()));
                    }
                    _ => {}
                };
            }
            Message::ActivationToken(entry, action, token, gpu_override) => {
                let Some(conn) = SHARED_ZBUS_SESSION.get().unwrap() else {
                    return self.update(Message::Hide);
                };

                let mut env_vars = Vec::new();
                if let Some(token) = token {
                    env_vars.push(("XDG_ACTIVATION_TOKEN".to_string(), token.clone()));
                    env_vars.push(("DESKTOP_STARTUP_ID".to_string(), token));
                }

                let gpu_id = self
                    .gpus
                    .as_deref()
                    .and_then(|gpus| match gpu_override {
                        GpuPreference::Default => gpu::Preference::Default.select(gpus),
                        GpuPreference::NonDefault => gpu::Preference::NonDefault.select(gpus),
                        GpuPreference::SpecificIdx(id) => Some(id as usize),
                    })
                    .map(gpu::Preference::Id);

                let gpus = self.gpus.clone();
                let conn = conn.clone();
                tokio::spawn(async move {
                    if entry.exec.is_some()
                        && let Err(why) = cosmic_launch::spawn(
                            &conn,
                            &*entry,
                            action.as_deref(),
                            gpus.as_deref().unwrap_or_default(),
                            gpu_id,
                            env_vars,
                            &[] as &[String],
                        )
                        .await
                    {
                        tracing::error!(?why, "failed to spawn application");
                    }
                });

                return self.update(Message::Hide);
            }
            Message::AltTab => {
                self.focus_next();
                return operation::snap_to(
                    SCROLLABLE.clone(),
                    RelativeOffset {
                        x: None,
                        y: Some(
                            (self.focused as f32 / (self.launcher_items.len() as f32 - 1.).max(1.))
                                .max(0.0),
                        ),
                    },
                );
            }
            Message::ShiftAltTab => {
                self.focus_previous();
                return operation::snap_to(
                    SCROLLABLE.clone(),
                    RelativeOffset {
                        x: None,
                        y: Some(
                            (self.focused as f32 / (self.launcher_items.len() as f32 - 1.).max(1.))
                                .max(0.0),
                        ),
                    },
                );
            }
            Message::CommitSwitch | Message::CancelSwitch => {
                let pending = std::mem::take(&mut self.queue);
                let input = std::mem::take(&mut self.switch_input);
                let task = if matches!(message, Message::CommitSwitch)
                    && (self.input_value.is_empty()
                        || self
                            .launcher_items
                            .get(self.focused)
                            .is_some_and(|row| row.window.is_some()))
                {
                    self.update(Message::Activate(None))
                } else {
                    self.hide()
                };
                if !pending.is_empty() {
                    self.queue = pending;
                    self.switch_input = input;
                    if let SwitchInput::Ordered {
                        waiting_for_results,
                        ..
                    } = &mut self.switch_input
                    {
                        *waiting_for_results = true;
                    }
                    // Result IDs and MRU order belong to one backend search.
                    self.start_switch_search();
                }
                return task;
            }
            Message::AltRelease if matches!(self.switch_input, SwitchInput::Ordered { .. }) => {}
            Message::AltRelease => {
                if self.alt_tab {
                    if self.surface_state == SurfaceState::Visible {
                        debug!("alt-tab modifier released; activating focused item");
                        return self.update(Message::Activate(None));
                    }

                    debug!(
                        "alt-tab modifier released before launcher was visible; deferring activation"
                    );
                    self.alt_tab_released = true;
                }
            }
        }
        Task::none()
    }

    fn dbus_activation(
        &mut self,
        msg: cosmic::dbus_activation::Message,
    ) -> iced::Task<cosmic::Action<Self::Message>> {
        match msg.msg {
            Details::Activate => {
                if self.surface_state != SurfaceState::Hidden {
                    return self.hide();
                }
                // hack: allow to close the launcher from the panel button
                if self.last_hide.elapsed().as_millis() > 100 {
                    self.request(launcher::Request::Search(String::new()));

                    self.surface_state = SurfaceState::WaitingToBeShown;
                    return Task::none();
                }
            }
            Details::ActivateAction { action, args } => {
                debug!("ActivateAction {}", action);
                if let [version, seat] = args.as_slice()
                    && version == "ordered-switch-v1"
                    && !seat.is_empty()
                    && let Some(task) = self.switch_input(&action, seat)
                {
                    return task;
                }

                let Ok(cmd) = LauncherTasks::from_str(&action) else {
                    return Task::none();
                };

                if self.surface_state == SurfaceState::Hidden {
                    self.surface_state = SurfaceState::WaitingToBeShown;
                }

                match cmd {
                    LauncherTasks::AltTab => {
                        if self.alt_tab {
                            if self.surface_state == SurfaceState::WaitingToBeShown
                                || self.launcher_items.is_empty()
                            {
                                self.queue.push_back(Message::AltTab);
                                return Task::none();
                            }
                            return self.update(Message::AltTab);
                        }

                        self.alt_tab = true;
                        self.alt_tab_released = false;
                        self.request(launcher::Request::Search(String::new()));
                        self.queue.push_back(Message::AltTab);
                    }
                    LauncherTasks::ShiftAltTab => {
                        if self.alt_tab {
                            if self.surface_state == SurfaceState::WaitingToBeShown
                                || self.launcher_items.is_empty()
                            {
                                self.queue.push_back(Message::ShiftAltTab);
                                return Task::none();
                            }
                            return self.update(Message::ShiftAltTab);
                        }

                        self.alt_tab = true;
                        self.alt_tab_released = false;
                        self.request(launcher::Request::Search(String::new()));
                        self.queue.push_back(Message::ShiftAltTab);
                    }
                    LauncherTasks::Input { input } => {
                        self.request(launcher::Request::Search(String::new()));
                        if let Some(input) = input {
                            self.hand_over.push_str(&input);
                        };
                    }
                    LauncherTasks::Close => {
                        return self.update(Message::Hide);
                    }
                }
            }
            Details::Open { .. } => {}
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Self::Message> {
        unreachable!("No main window")
    }

    #[allow(clippy::too_many_lines)]
    fn view_window(&self, id: SurfaceId) -> Element<'_, Self::Message> {
        if id == self.window_id {
            let launcher_entry = text_input::search_input(fl!("type-to-search"), &self.input_value)
                .on_input(Message::InputChanged)
                .on_paste(Message::InputChanged)
                .on_submit(|_| Message::Activate(None))
                .on_tab(Message::TabPress)
                .style(cosmic::theme::TextInput::Custom {
                    active: Box::new(|theme| theme.focused(&cosmic::theme::TextInput::Search)),
                    error: Box::new(|theme| theme.focused(&cosmic::theme::TextInput::Search)),
                    hovered: Box::new(|theme| theme.focused(&cosmic::theme::TextInput::Search)),
                    focused: Box::new(|theme| theme.focused(&cosmic::theme::TextInput::Search)),
                    disabled: Box::new(|theme| theme.disabled(&cosmic::theme::TextInput::Search)),
                })
                .width(600.)
                .id(INPUT_ID.clone())
                .always_active();

            let buttons: Vec<_> = self
                .launcher_items
                .iter()
                .enumerate()
                .flat_map(|(i, item)| {
                    let (name, desc) = if item.window.is_some() {
                        (&item.description, &item.name)
                    } else {
                        (&item.name, &item.description)
                    };

                    let name = Column::with_children(name.lines().map(|line| {
                        text::body(line.to_string())
                            .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                            .align_x(Horizontal::Left)
                            .align_y(Vertical::Center)
                            .class(cosmic::theme::Text::Custom(|t| {
                                let theme = t.cosmic();
                                cosmic::iced::widget::text::Style {
                                    color: Some(theme.on_bg_color().into()),
                                    selected_fill: theme.accent_color().into(),
                                    selected_text_color: Some(theme.on_accent_color().into()),
                                }
                            }))
                            .into()
                    }));

                    let desc = Column::with_children(desc.lines().map(|line| {
                        text::caption(line.to_string())
                            .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                            .align_x(Horizontal::Left)
                            .align_y(Vertical::Center)
                            .class(theme::Text::Custom(|t| {
                                let theme = t.cosmic();
                                cosmic::iced::widget::text::Style {
                                    color: Some(theme.on_bg_color().into()),
                                    selected_fill: theme.accent_color().into(),
                                    selected_text_color: Some(theme.on_accent_color().into()),
                                }
                            }))
                            .into()
                    }));

                    let mut button_content = Vec::new();
                    if !self.alt_tab
                        && let Some(source) = item.category_icon.as_ref()
                    {
                        let icon_handle = match source {
                            IconSource::Name(name) => {
                                if Path::new(name.as_ref()).exists() {
                                    icon::from_path(Path::new(name.as_ref()).into())
                                } else {
                                    icon::from_name(name.as_ref()).handle()
                                }
                            }

                            IconSource::Mime(mime) => {
                                icon::from_name(mime.as_ref().replace('/', "-")).handle()
                            }
                        };

                        button_content.push(
                            icon(icon_handle)
                                .width(Length::Fixed(16.0))
                                .height(Length::Fixed(16.0))
                                .class(cosmic::theme::Svg::Custom(Rc::new(|theme| {
                                    cosmic::iced::widget::svg::Style {
                                        color: Some(theme.cosmic().on_bg_color().into()),
                                    }
                                })))
                                .into(),
                        );
                    }
                    if let Some(Some(icon_handle)) = self.launcher_item_icon_handles.get(i) {
                        button_content.push(
                            icon(icon_handle.clone())
                                .width(Length::Fixed(32.0))
                                .height(Length::Fixed(32.0))
                                .into(),
                        );
                    }

                    button_content.push(column![name, desc].width(Length::FillPortion(5)).into());
                    if i < 10 {
                        button_content.push(
                            container(
                                text::body(format!("Ctrl + {}", (i + 1) % 10))
                                    .align_y(Vertical::Center)
                                    .align_x(Horizontal::Right)
                                    .class(theme::Text::Custom(|t| {
                                        let theme = t.cosmic();
                                        cosmic::iced::widget::text::Style {
                                            color: Some(theme.on_bg_color().into()),
                                            selected_fill: theme.accent_color().into(),
                                            selected_text_color: Some(
                                                theme.on_accent_color().into(),
                                            ),
                                        }
                                    })),
                            )
                            .width(Length::FillPortion(1))
                            .center_y(Length::Shrink)
                            .align_y(Vertical::Center)
                            .align_x(Horizontal::Right)
                            .into(),
                        );
                    }
                    let is_focused = i == self.focused;
                    let btn = mouse_area(
                        cosmic::widget::button::custom(
                            row(button_content).spacing(8).align_y(Alignment::Center),
                        )
                        .id(self.result_ids[i].clone())
                        .width(Length::Fill)
                        .on_press(Message::ActivateRow(id, i))
                        .padding([8, 24])
                        .class(Button::Custom {
                            active: Box::new(move |focused, theme| {
                                let focused = is_focused || focused;
                                let rad_s = theme.cosmic().corner_radii.radius_s;
                                let a = if focused {
                                    button::Catalog::hovered(theme, focused, focused, &Button::Text)
                                } else {
                                    button::Catalog::active(theme, focused, focused, &Button::Text)
                                };
                                button::Style {
                                    border_radius: rad_s.into(),
                                    outline_width: 0.0,
                                    ..a
                                }
                            }),
                            hovered: Box::new(move |focused, theme| {
                                let focused = is_focused || focused;
                                let rad_s = theme.cosmic().corner_radii.radius_s;

                                let text = button::Catalog::hovered(
                                    theme,
                                    focused,
                                    focused,
                                    &Button::Text,
                                );
                                button::Style {
                                    border_radius: rad_s.into(),
                                    outline_width: 0.0,
                                    ..text
                                }
                            }),
                            disabled: Box::new(|theme| {
                                let rad_s = theme.cosmic().corner_radii.radius_s;

                                let text = button::Catalog::disabled(theme, &Button::Text);
                                button::Style {
                                    border_radius: rad_s.into(),
                                    outline_width: 0.0,
                                    ..text
                                }
                            }),
                            pressed: Box::new(move |focused, theme| {
                                let focused = is_focused || focused;
                                let rad_s = theme.cosmic().corner_radii.radius_s;

                                let text = button::Catalog::pressed(
                                    theme,
                                    focused,
                                    focused,
                                    &Button::Text,
                                );
                                button::Style {
                                    border_radius: rad_s.into(),
                                    outline_width: 0.0,
                                    ..text
                                }
                            }),
                        }),
                    )
                    .on_right_release(Message::Context(i));
                    if i == self.launcher_items.len() - 1 {
                        vec![btn.into()]
                    } else {
                        vec![btn.into(), divider::horizontal::light().into()]
                    }
                })
                .collect();

            let mut content = if self.alt_tab {
                Column::new()
                    .max_width(600)
                    .spacing(16)
                    .width(Length::Fixed(600.))
                    .height(Length::Shrink)
            } else {
                column![launcher_entry]
                    .max_width(600)
                    .width(Length::Shrink)
                    .height(Length::Shrink)
                    .spacing(16)
            };

            if buttons.len() > SCROLL_MIN {
                content = content.push(
                    container(scrollable(components::list::column(buttons)).id(SCROLLABLE.clone()))
                        .max_height(504),
                );
            } else if !buttons.is_empty() {
                content = content.push(components::list::column(buttons));
            }

            let window = Column::new().push(
                container(id_container(content, MAIN_ID.clone()))
                    .width(Length::Shrink)
                    .height(Length::Shrink)
                    .class(Container::Custom(Box::new(|theme| {
                        let t = theme.cosmic();
                        let radii = t.radius_s().map(|x| if x < 4.0 { x } else { x + 4.0 });

                        container::Style {
                            text_color: Some(t.on_bg_color().into()),
                            icon_color: Some(t.on_bg_color().into()),
                            background: Some(
                                Color::from(t.background(theme.transparent).base).into(),
                            ),
                            border: Border {
                                radius: radii.into(),
                                width: 1.0,
                                color: t.bg_divider().into(),
                            },
                            shadow: Shadow::default(),
                            snap: true,
                        }
                    })))
                    .padding([24, 32]),
            );

            let autosize = autosize::autosize(
                if self.menu.is_some() {
                    Element::from(
                        mouse_area(window)
                            .on_release(Message::CloseContextMenu)
                            .on_right_release(Message::CloseContextMenu),
                    )
                } else {
                    window.into()
                },
                AUTOSIZE_ID.clone(),
            );
            return Element::from(autosize);
        }
        if id == *MENU_ID {
            let Some((i, options)) = self.menu.as_ref() else {
                return container(horizontal_space().width(Length::Fixed(1.0)))
                    .width(Length::Fixed(1.0))
                    .height(Length::Fixed(1.0))
                    .into();
            };
            let list_column = Column::with_children(options.iter().map(|option| {
                menu_button(text::body(&option.name))
                    .on_press(Message::MenuButton(*i, option.id))
                    .into()
            }))
            .padding([8, 0]);

            return container(
                container(scrollable(list_column)).class(theme::Container::custom(|theme| {
                    let cosmic = theme.cosmic();
                    let corners = cosmic.corner_radii;
                    container::Style {
                        text_color: Some(cosmic.background(theme.transparent).on.into()),
                        background: Some(
                            Color::from(cosmic.background(theme.transparent).base).into(),
                        ),
                        border: Border {
                            radius: corners.radius_m.into(),
                            width: 1.0,
                            color: cosmic.background(theme.transparent).divider.into(),
                        },
                        shadow: Shadow::default(),
                        icon_color: Some(cosmic.background(theme.transparent).on.into()),
                        snap: true,
                    }
                })),
            )
            .width(Length::Shrink)
            .height(Length::Shrink)
            .align_x(Horizontal::Center)
            .align_y(Vertical::Top)
            .into();
        }

        vertical_space().height(Length::Fixed(1.0)).into()
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        Subscription::batch(vec![
            launcher::subscription(0).map(Message::LauncherEvent),
            listen_raw(|e, status, id| match e {
                cosmic::iced::Event::PlatformSpecific(PlatformSpecific::Wayland(
                    wayland::Event::Layer(e, _, layer_id),
                )) => Some(Message::Layer(e, layer_id)),
                cosmic::iced::Event::PlatformSpecific(PlatformSpecific::Wayland(
                    wayland::Event::OverlapNotify(event, ..),
                )) => Some(Message::Overlap(event)),
                cosmic::iced::Event::PlatformSpecific(PlatformSpecific::Wayland(
                    wayland::Event::Output(event, _),
                )) => Some(Message::Output(event)),
                cosmic::iced::Event::Keyboard(iced::keyboard::Event::KeyReleased {
                    key: Key::Named(Named::Alt | Named::Super | Named::Control),
                    ..
                }) => Some(Message::AltRelease),
                cosmic::iced::Event::Keyboard(iced::keyboard::Event::KeyReleased {
                    modifiers,
                    ..
                }) if alt_tab_modifier_is_released(modifiers) => Some(Message::AltRelease),
                cosmic::iced::Event::Keyboard(iced::keyboard::Event::ModifiersChanged(
                    modifiers,
                )) if alt_tab_modifier_is_released(modifiers) => Some(Message::AltRelease),
                cosmic::iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key,
                    text: _,
                    modifiers,
                    ..
                }) => match key {
                    Key::Character(c) if modifiers.control() && (c == "p" || c == "k") => {
                        Some(Message::KeyboardNav(keyboard_nav::Action::FocusPrevious))
                    }
                    Key::Character(c) if modifiers.control() && (c == "n" || c == "j") => {
                        Some(Message::KeyboardNav(keyboard_nav::Action::FocusNext))
                    }
                    Key::Character(c) if modifiers.control() => {
                        let nums = (1..10)
                            .map(|n| (n.to_string(), ((n + 10) % 10) - 1))
                            .collect::<Vec<_>>();
                        nums.iter()
                            .find_map(|n| (n.0 == c).then(|| Message::ActivateRow(id, n.1)))
                    }
                    Key::Named(Named::ArrowUp) => {
                        Some(Message::KeyboardNav(keyboard_nav::Action::FocusPrevious))
                    }
                    Key::Named(Named::ArrowDown) => {
                        Some(Message::KeyboardNav(keyboard_nav::Action::FocusNext))
                    }
                    Key::Named(Named::Escape) => Some(Message::Escape(id)),
                    Key::Named(Named::Tab) => Some(Message::TabPress),
                    Key::Named(Named::Backspace)
                        if matches!(status, Status::Ignored) && modifiers.is_empty() =>
                    {
                        Some(Message::Backspace)
                    }
                    _ => None,
                },
                cosmic::iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                    Some(Message::CursorMoved(position))
                }
                cosmic::iced::Event::Window(WindowEvent::Opened { position: _, size }) => {
                    Some(Message::Opened(size, id))
                }
                cosmic::iced::Event::Window(WindowEvent::Resized(s)) => {
                    Some(Message::Opened(s, id))
                }
                _ => None,
            }),
        ])
    }
}

#[cfg(test)]
mod switcher_tests {
    use super::*;
    use cosmic::Application;

    fn app() -> (CosmicLauncher, mpsc::Receiver<launcher::Request>) {
        let (mut app, _) = CosmicLauncher::init(Core::default(), Args { subcommand: None });
        let (tx, rx) = mpsc::channel(16);
        app.tx = Some(tx);
        (app, rx)
    }

    fn selected(rx: &mut mpsc::Receiver<launcher::Request>) -> Vec<u32> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|r| match r {
                launcher::Request::Activate(id) => Some(id),
                _ => None,
            })
            .collect()
    }

    fn command(app: &mut CosmicLauncher, action: &str, seat: &str) {
        let _ = app.dbus_activation(cosmic::dbus_activation::Message {
            activation_token: None,
            desktop_startup_id: None,
            msg: Details::ActivateAction {
                action: format!("\"{action}\""),
                args: vec!["ordered-switch-v1".into(), seat.into()],
            },
        });
    }

    fn results(app: &mut CosmicLauncher, ids: [u32; 3]) {
        let entries = ids
            .into_iter()
            .map(|id| SearchResult {
                id,
                name: id.to_string(),
                description: String::new(),
                icon: None,
                category_icon: None,
                window: Some((0, id)),
            })
            .collect();
        let _ = app.update(Message::LauncherEvent(launcher::Event::Response(
            pop_launcher::Response::Update(entries),
        )));
    }

    #[test]
    fn separate_gestures_before_results_commit_in_input_order() {
        let (mut app, mut rx) = app();
        for _ in 0..2 {
            command(&mut app, "AltTab", "seat-0");
            command(&mut app, "SwitcherCommit", "seat-0");
        }
        results(&mut app, [12, 11, 10]);
        let mut activations = selected(&mut rx);
        assert_eq!(activations, [11]);
        assert_eq!(app.surface_state, SurfaceState::WaitingToBeShown);
        results(&mut app, [12, 10, 11]);
        activations.extend(selected(&mut rx));
        assert_eq!(activations, [11, 10]);
        assert_eq!(app.surface_state, SurfaceState::Hidden);
    }

    #[test]
    fn held_gesture_ignores_raw_release_and_foreign_commit() {
        let (mut app, mut rx) = app();
        command(&mut app, "AltTab", "seat-0");
        results(&mut app, [12, 11, 10]);
        let _ = app.update(Message::AltRelease);
        command(&mut app, "SwitcherCommit", "seat-1");
        command(&mut app, "AltTab", "seat-0");
        command(&mut app, "SwitcherCommit", "seat-0");
        assert_eq!(selected(&mut rx), [12]);
    }
    #[test]
    fn normal_text_search_is_not_a_switch_selection() {
        let (mut app, mut rx) = app();
        app.surface_state = SurfaceState::Visible;
        for query in ["old", "new"] {
            let _ = app.update(Message::InputChanged(query.into()));
        }
        results(&mut app, [5, 4, 3]);
        command(&mut app, "AltTab", "seat-0");
        let _ = app.update(Message::AltRelease);
        command(&mut app, "SwitcherCommit", "seat-0");
        assert!(
            selected(&mut rx).is_empty(),
            "stale row was activated before switch results"
        );
        results(&mut app, [8, 7, 6]);
        results(&mut app, [12, 11, 10]);
        assert_eq!(selected(&mut rx), [11]);
    }
    #[test]
    fn closed_text_search_cannot_supply_a_pending_window_switch() {
        let (mut app, mut rx) = app();
        app.surface_state = SurfaceState::Visible;
        let _ = app.update(Message::InputChanged("text".into()));
        let _ = app.update(Message::Hide);
        command(&mut app, "AltTab", "seat-0");
        command(&mut app, "SwitcherCommit", "seat-0");
        results(&mut app, [5, 4, 3]);
        assert!(
            selected(&mut rx).is_empty(),
            "accepted a closed text search"
        );
        results(&mut app, [12, 11, 10]);
        assert_eq!(selected(&mut rx), [11]);
    }
}
