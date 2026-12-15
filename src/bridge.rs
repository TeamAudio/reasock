//! Main-thread state and protocol handling.
//!
//! Everything here runs on REAPER's main thread, from either the timer or the
//! command hooks. Running an action re-enters the command hook synchronously,
//! so no lock may be held across `main_on_command_ex`.

use crate::api;
use crate::collection::{self, Options};
use crate::events::Tracker;
use crate::log::log;
use crate::model;
use crate::protocol::{self, RpcError};
use crate::server::{ConnId, Inbound, Outbox};
use crate::types::{
    ActionCapabilities, ActionContext, ActionTriggered, Capabilities, CommandRef, DebugStats,
    DebugStatsParams, Empty, EventCapabilities, EventName, InitializeParams, InitializeResult,
    RanAction, ReaperInfo, RegisterActionParams, RegisteredAction, RunActionParams, ServerInfo,
    SetActionStateParams,
    Subscription, SubscriptionParams, Subscriptions, UnregisterActionParams,
};
use reaper_medium::{
    ActionValueChange, CommandId, HookCommand, HookCommand2, ProjectContext, Reaper,
    ReaperSession, SectionContext, ToggleAction, ToggleActionResult, WindowContext,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::cell::RefCell;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

struct Connection {
    /// Set by `initialize`; used to namespace this connection's actions.
    client: Option<String>,
    /// Opened by a script inside REAPER rather than over the socket, so it
    /// needs no token.
    local: bool,
    outbox: Outbox,
    subscriptions: BTreeMap<EventName, Options>,
    /// Subscribed since the last tick; owed the current snapshot.
    pending_initial: BTreeSet<EventName>,
}

struct Action {
    conn: ConnId,
    id: String,
    command_name: String,
    registration: Box<CustomAction>,
}

/// Actions are registered with `custom_action` rather than `command_id` +
/// `gaccel`: the latter loses the command name after an unregister/re-register
/// cycle, which REAPER then saves into reaper-kb.ini as a blank `_` binding.
///
/// Mirrors `custom_action_register_t` from reaper_plugin.h, which reaper-low
/// does not bind. Boxed so REAPER can hold on to a stable address.
#[repr(C)]
struct CustomActionRegister {
    unique_section_id: c_int,
    id_str: *const c_char,
    name: *const c_char,
    extra: *mut c_void,
}

struct CustomAction {
    register: CustomActionRegister,
    _id_str: CString,
    _name: CString,
}

// The raw pointers only ever point into the CStrings owned alongside them.
unsafe impl Send for CustomAction {}

impl CustomAction {
    fn remove(mut self: Box<Self>) {
        unsafe {
            Reaper::get().low().plugin_register(
                c"-custom_action".as_ptr(),
                &mut self.register as *mut CustomActionRegister as *mut c_void,
            );
        }
    }
}

#[derive(Default)]
struct State {
    connections: HashMap<ConnId, Connection>,
    actions: HashMap<CommandId, Action>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// The on/off state of toggle actions, by command ID. A lock of its own, held
/// only for map lookups and never while calling REAPER: REAPER asks for
/// toggle states whenever it draws a menu or toolbar, including from inside
/// our own calls into it.
static TOGGLES: Mutex<BTreeMap<u32, bool>> = Mutex::new(BTreeMap::new());

fn set_toggle(command: CommandId, state: Option<bool>) {
    let mut toggles = lock(&TOGGLES);
    match state {
        Some(on) => toggles.insert(command.get(), on),
        None => toggles.remove(&command.get()),
    };
    drop(toggles);
    Reaper::get().low().RefreshToolbar2(0, command.get() as c_int);
}

/// Tells REAPER whether our actions are on or off, for menu checkmarks and
/// toolbar buttons.
pub struct Toggles;
impl ToggleAction for Toggles {
    fn call(command: CommandId) -> ToggleActionResult {
        match lock(&TOGGLES).get(&command.get()) {
            Some(true) => ToggleActionResult::On,
            Some(false) => ToggleActionResult::Off,
            None => ToggleActionResult::NotRelevant,
        }
    }
}
static TRACKER: Mutex<Option<Tracker>> = Mutex::new(None);
static INBOX: Mutex<Option<Receiver<Inbound>>> = Mutex::new(None);
/// Kept alive for the life of REAPER; dropping it unregisters the hooks.
static SESSION: Mutex<Option<ReaperSession>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(lock(&STATE).get_or_insert_with(State::default))
}

pub fn init(inbox: Receiver<Inbound>, session: ReaperSession) {
    *lock(&INBOX) = Some(inbox);
    *lock(&SESSION) = Some(session);
    register_builtin_actions();
}

/// ReaSock's own actions, as opposed to those clients register.
static OPEN_DOCS: std::sync::OnceLock<CommandId> = std::sync::OnceLock::new();

fn register_builtin_actions() {
    match register_custom_action("REASOCK_OPEN_DOCS", "ReaSock: Open API documentation") {
        Ok((command, registration)) => {
            // Registered for REAPER's lifetime.
            Box::leak(registration);
            let _ = OPEN_DOCS.set(command);
        }
        Err(error) => log!("couldn't register the documentation action: {}", error.message),
    }
}

/// Set once REAPER starts exiting. REAPER can still run the timer after the
/// at-exit hook; from then on it does nothing, so no late message, disconnect
/// or tick calls into a REAPER that is shutting down.
static EXITING: AtomicBool = AtomicBool::new(false);

pub extern "C" fn on_timer() {
    if EXITING.load(Ordering::SeqCst) {
        return;
    }
    let result = std::panic::catch_unwind(|| {
        let started = Instant::now();
        let pending: Vec<Inbound> = match lock(&INBOX).as_ref() {
            Some(inbox) => inbox.try_iter().collect(),
            None => return,
        };
        let superseded = superseded_calls(&pending);
        for (index, message) in pending.into_iter().enumerate() {
            match message {
                // Dropping the message releases its pending count.
                Inbound::Message { conn, .. } if superseded.contains_key(&index) => {
                    crate::audition::count_superseded();
                    if let Some(Some(id)) = superseded.get(&index) {
                        let error = RpcError::reason(&protocol::STALE_GENERATION, "superseded");
                        send(conn, protocol::error_reply(id.clone(), error));
                    }
                }
                // One bad message mustn't lose the others (a stop, a disconnect).
                message => {
                    let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        handle_inbound(message)
                    }));
                    if handled.is_err() {
                        log!("panic handling a message");
                    }
                }
            }
        }
        close_idle_locals();
        crate::edit::tick();
        crate::audition::tick();
        poll_events();
        drop_slow_connections();
        lock(&TRACKER)
            .get_or_insert_with(Tracker::default)
            .stats
            .record_timer(started.elapsed());
    });
    if result.is_err() {
        log!("panic in timer");
    }
}

/// An audition call that passed every check that doesn't need REAPER: a
/// JSON-RPC 2.0 request with an id, and params of the right shape. Only these
/// may supersede other calls, so a malformed later call never drops valid
/// queued work.
#[derive(Debug, Clone, PartialEq)]
enum AuditionCall {
    Play(u64),
    Seek(u64),
    Stop(u64),
    Close,
}

/// The call, its session and its request id, if `text` is a valid audition
/// request.
fn audition_call(text: &str) -> Option<(AuditionCall, String, serde_json::Value)> {
    use crate::types::{AuditionPlayParams, AuditionSeekParams, AuditionSessionParams, AuditionStopParams};
    if !text.contains("\"audition.") {
        return None;
    }
    let serde_json::Value::Object(mut call) = serde_json::from_str::<serde_json::Value>(text).ok()? else {
        return None;
    };
    if call.get("jsonrpc").and_then(|value| value.as_str()) != Some("2.0") {
        return None;
    }
    let id = call.remove("id").filter(|id| id.is_string() || id.is_number())?;
    let method = call.remove("method")?;
    let params = call.remove("params")?;
    let typed = match method.as_str()? {
        "audition.play" => {
            let p: AuditionPlayParams = serde_json::from_value(params).ok()?;
            let range_ok = p.start_sec.is_finite() && p.end_sec.is_finite() && 0.0 <= p.start_sec && p.start_sec < p.end_sec;
            let gain_ok = p.gain.is_finite() && (0.0..=1.0).contains(&p.gain);
            (range_ok && gain_ok && !p.path.is_empty()).then_some((AuditionCall::Play(p.generation), p.session))?
        }
        "audition.seek" => {
            let p: AuditionSeekParams = serde_json::from_value(params).ok()?;
            p.position_sec.is_finite().then_some((AuditionCall::Seek(p.generation), p.session))?
        }
        "audition.stop" => {
            let p: AuditionStopParams = serde_json::from_value(params).ok()?;
            (AuditionCall::Stop(p.generation), p.session)
        }
        "audition.close" => {
            let p: AuditionSessionParams = serde_json::from_value(params).ok()?;
            (AuditionCall::Close, p.session)
        }
        _ => return None,
    };
    Some((typed.0, typed.1, id))
}

/// Of `calls` (index, connection, call, session, id), in arrival order, those
/// a later call makes pointless, with their ids. Per session, and only for
/// calls the lease owner (`high_water` is Some) would accept: a play drops
/// earlier plays and seeks of lower generations, a seek drops earlier seeks
/// of the same or lower generation, a stop drops earlier plays and seeks up to
/// its generation, and a close drops everything before it.
fn superseded_among(
    calls: &[(usize, ConnId, AuditionCall, String, serde_json::Value)],
    high_water: impl Fn(ConnId, &str) -> Option<u64>,
) -> HashMap<usize, Option<serde_json::Value>> {
    #[derive(Default)]
    struct Later {
        play: Option<u64>,
        seek: Option<u64>,
        fence: Option<u64>,
    }
    let mut later: HashMap<(ConnId, String), Later> = HashMap::new();
    let mut superseded = HashMap::new();
    for (index, conn, call, session, id) in calls.iter().rev() {
        let Some(high_water) = high_water(*conn, session) else {
            continue;
        };
        let after = later.entry((*conn, session.clone())).or_default();
        let fenced = |g: u64| after.fence.is_some_and(|fence| fence >= g);
        let dropped = match *call {
            AuditionCall::Play(g) if g > high_water => {
                let dropped = fenced(g) || after.play.is_some_and(|play| play > g);
                if !dropped {
                    after.play = after.play.max(Some(g));
                }
                dropped
            }
            AuditionCall::Seek(g) => {
                let dropped = fenced(g)
                    || after.play.is_some_and(|play| play > g)
                    || after.seek.is_some_and(|seek| seek >= g);
                if !dropped {
                    after.seek = after.seek.max(Some(g));
                }
                dropped
            }
            AuditionCall::Stop(g) if g >= high_water => {
                after.fence = after.fence.max(Some(g));
                false
            }
            AuditionCall::Close => {
                after.fence = Some(u64::MAX);
                false
            }
            _ => false,
        };
        if dropped {
            superseded.insert(*index, Some(id.clone()));
        }
    }
    superseded
}

/// Audition calls among one tick's inbound messages that later ones make
/// pointless; see `superseded_among`.
fn superseded_calls(pending: &[Inbound]) -> HashMap<usize, Option<serde_json::Value>> {
    let calls: Vec<_> = pending
        .iter()
        .enumerate()
        .filter_map(|(index, message)| match message {
            Inbound::Message { conn, text, .. } => {
                let (call, session, id) = audition_call(text)?;
                Some((index, *conn, call, session, id))
            }
            _ => None,
        })
        .collect();
    if calls.is_empty() {
        return HashMap::new();
    }
    superseded_among(&calls, crate::audition::high_water)
}

thread_local! {
    /// Connections whose outbox overflowed this tick.
    static SLOW: RefCell<Vec<ConnId>> = const { RefCell::new(Vec::new()) };
}

/// Queues `text` for `conn`, noting the connection if it can't keep up.
fn deliver(conn: ConnId, outbox: &Outbox, text: String) {
    if !outbox.send(text) {
        // Tolerates torn-down thread storage: this also runs as REAPER exits.
        let _ = SLOW.try_with(|slow| {
            if let Ok(mut slow) = slow.try_borrow_mut() {
                slow.push(conn);
            }
        });
    }
}

/// Drops connections that fell too far behind; their threads then close them.
fn drop_slow_connections() {
    let slow: Vec<ConnId> = SLOW.try_with(|slow| slow.take()).unwrap_or_default();
    let mut seen = BTreeSet::new();
    for conn in slow {
        let live = with_state(|state| state.connections.contains_key(&conn));
        if seen.insert(conn) && live {
            log!("conn {conn}: too many unread messages; disconnecting");
            disconnect(conn);
        }
    }
}

fn handle_inbound(message: Inbound) {
    match message {
        Inbound::Connected { conn, outbox } => with_state(|state| {
            let connection = Connection {
                client: None,
                local: false,
                outbox,
                subscriptions: BTreeMap::new(),
                pending_initial: BTreeSet::new(),
            };
            state.connections.insert(conn, connection);
        }),
        Inbound::Message { conn, text, pending } => {
            let reply = protocol::handle_text(&text, |method, params| timed_call(conn, method, params));
            if let Some(reply) = reply {
                send(conn, reply);
            }
            drop(pending);
        }
        Inbound::Disconnected { conn } => disconnect(conn),
    }
}

fn disconnect(conn: ConnId) {
    crate::audition::disconnected(conn);
    let removed: Vec<(CommandId, Action)> = with_state(|state| {
        state.connections.remove(&conn);
        let commands: Vec<CommandId> = state
            .actions
            .iter()
            .filter(|(_, action)| action.conn == conn)
            .map(|(command, _)| *command)
            .collect();
        commands
            .into_iter()
            .filter_map(|command| Some((command, state.actions.remove(&command)?)))
            .collect()
    });
    for (command, action) in removed {
        action.registration.remove();
        set_toggle(command, None);
        log!("conn {conn}: unregistered _{}", action.command_name);
    }
}

pub(crate) fn send(conn: ConnId, text: String) {
    let outbox = with_state(|state| state.connections.get(&conn).map(|c| c.outbox.clone()));
    if let Some(outbox) = outbox {
        deliver(conn, &outbox, text);
    }
}

/// Drops every connection, so WebSocket clients get a close frame rather than
/// a reset when REAPER exits. Runs once; the timer stops working from here on.
pub fn shutdown() {
    if EXITING.swap(true, Ordering::SeqCst) {
        return;
    }
    crate::audition::shutdown();
    with_state(|state| state.connections.clear());
    with_locals(|locals| locals.clear());
}

/// This connection's client name, once it has called `initialize`.
pub fn client(conn: ConnId) -> Option<String> {
    with_state(|state| state.connections.get(&conn).and_then(|c| c.client.clone()))
}

/// Names must be usable inside REAPER command names; see `types::NAME_PATTERN`.
fn validate_name(value: &str, what: &str) -> Result<(), RpcError> {
    let valid = !value.is_empty()
        && value.len() <= 32
        && value.chars().all(|c| c.is_ascii_alphanumeric());
    if valid {
        Ok(())
    } else {
        Err(RpcError::invalid_params(format!(
            "{what} must be 1-32 ASCII letters or digits"
        )))
    }
}

pub fn initialize(conn: ConnId, params: InitializeParams) -> Result<InitializeResult, RpcError> {
    let client = params.client.name;
    validate_name(&client, "client.name")?;
    let version = params
        .client
        .version
        .map(|version| format!(" {version}"))
        .unwrap_or_default();
    with_state(|state| {
        let connection = state
            .connections
            .get_mut(&conn)
            .ok_or_else(|| RpcError::internal("unknown connection"))?;
        if connection.client.is_some() {
            return Err(RpcError::already_initialized());
        }
        let token_ok = params.token.as_deref().is_some_and(crate::discovery::token_matches);
        if !connection.local && !token_ok {
            log!("conn {conn}: refused initialize with a missing or wrong token");
            return Err(RpcError::app(&protocol::UNAUTHORIZED, protocol::UNAUTHORIZED.message));
        }
        connection.client = Some(client.clone());
        Ok(())
    })?;
    log!(
        "conn {conn}: initialized as {client}{version} (protocol {})",
        params.protocol_version
    );
    Ok(InitializeResult {
        protocol_version: protocol::PROTOCOL_VERSION.into(),
        server: ServerInfo {
            name: "reasock".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        },
        reaper: ReaperInfo {
            version: model::reaper_version(),
        },
        connection: conn,
        capabilities: Capabilities {
            actions: ActionCapabilities {
                register: true,
                run: true,
            },
            events: EventCapabilities {
                available: EventName::ALL.to_vec(),
            },
            methods: crate::api::methods()
                .iter()
                .map(|entry| entry.name.to_owned())
                .collect(),
            audition_fx: crate::types::AuditionFxCapabilities {
                version: 0,
                copy_to_take: true,
            },
        },
    })
}

pub fn register_action(
    conn: ConnId,
    client: &str,
    params: RegisterActionParams,
) -> Result<RegisteredAction, RpcError> {
    let RegisterActionParams { id, label, toggle } = params;
    validate_name(&id, "id")?;
    if label.is_empty() {
        return Err(RpcError::invalid_params("label must not be empty"));
    }
    let command_name = format!("REASOCK_{client}_{id}");
    let registered = |command: CommandId| RegisteredAction {
        command: format!("_{command_name}"),
        command_id: command.get(),
    };

    let existing = with_state(|state| {
        state
            .actions
            .iter()
            .find(|(_, action)| action.command_name == command_name)
            .map(|(command, action)| (*command, action.conn))
    });
    // A toggle starts off; registering again keeps its state.
    let make_toggle = |command: CommandId| {
        if toggle == Some(true) && !lock(&TOGGLES).contains_key(&command.get()) {
            set_toggle(command, Some(false));
        }
    };
    match existing {
        Some((command, owner)) if owner == conn => {
            make_toggle(command);
            return Ok(registered(command));
        }
        Some(_) => {
            return Err(RpcError::app(
                &protocol::ACTION_CONFLICT,
                format!("_{command_name} is owned by another connection"),
            ))
        }
        None => {}
    }

    let description = format!("ReaSock ({client}): {label}");
    let (command, registration) = register_custom_action(&command_name, &description)?;
    log!("conn {conn}: registered _{command_name} as {}", command.get());

    with_state(|state| {
        state.actions.insert(
            command,
            Action {
                conn,
                id,
                command_name: command_name.clone(),
                registration,
            },
        )
    });
    make_toggle(command);
    Ok(registered(command))
}

pub fn set_action_state(conn: ConnId, params: SetActionStateParams) -> Result<Empty, RpcError> {
    validate_name(&params.id, "id")?;
    let command = with_state(|state| {
        state
            .actions
            .iter()
            .find(|(_, action)| action.conn == conn && action.id == params.id)
            .map(|(command, _)| *command)
    })
    .ok_or_else(|| RpcError::app(&protocol::UNKNOWN_ACTION, format!("no action with id {}", params.id)))?;
    if !lock(&TOGGLES).contains_key(&command.get()) {
        return Err(RpcError::invalid_params(format!(
            "{} wasn't registered with toggle: true",
            params.id
        )));
    }
    set_toggle(command, Some(params.on));
    Ok(Empty {})
}

fn register_custom_action(
    command_name: &str,
    description: &str,
) -> Result<(CommandId, Box<CustomAction>), RpcError> {
    let id_str = CString::new(command_name).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let name = CString::new(description).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let mut action = Box::new(CustomAction {
        register: CustomActionRegister {
            unique_section_id: 0,
            id_str: id_str.as_ptr(),
            name: name.as_ptr(),
            extra: std::ptr::null_mut(),
        },
        _id_str: id_str,
        _name: name,
    });
    let raw_id = unsafe {
        Reaper::get().low().plugin_register(
            c"custom_action".as_ptr(),
            &mut action.register as *mut CustomActionRegister as *mut c_void,
        )
    };
    if raw_id <= 0 {
        return Err(RpcError::app(
            &protocol::REGISTRATION_FAILED,
            format!("REAPER refused _{command_name}"),
        ));
    }
    Ok((CommandId::new(raw_id as u32), action))
}

pub fn unregister_action(conn: ConnId, params: UnregisterActionParams) -> Result<Empty, RpcError> {
    let id = params.id;
    validate_name(&id, "id")?;
    let removed = with_state(|state| {
        let command = state
            .actions
            .iter()
            .find(|(_, action)| action.conn == conn && action.id == id)
            .map(|(command, _)| *command)?;
        Some((command, state.actions.remove(&command)?))
    });
    let (command, action) = removed.ok_or_else(|| {
        RpcError::app(&protocol::UNKNOWN_ACTION, format!("no action with id {id}"))
    })?;
    action.registration.remove();
    set_toggle(command, None);
    log!("conn {conn}: unregistered _{}", action.command_name);
    Ok(Empty {})
}

pub fn run_action(params: RunActionParams) -> Result<RanAction, RpcError> {
    let reaper = Reaper::get();
    let unknown = |what: String| RpcError::app(&protocol::UNKNOWN_COMMAND, what);
    let command = match &params.command {
        CommandRef::Id(0) => return Err(RpcError::invalid_params("command IDs start at 1")),
        CommandRef::Name(name) if name.is_empty() => {
            return Err(RpcError::invalid_params("command must not be empty"))
        }
        CommandRef::Id(id) => Some(CommandId::new(*id)),
        CommandRef::Name(name) => reaper.named_command_lookup(name.as_str()),
    }
    .ok_or_else(|| unknown(format!("unknown command: {:?}", params.command)))?;
    // REAPER keeps resolving names of unregistered actions (that's how their
    // key bindings survive), so check the action list instead.
    let available = unsafe {
        reaper.kbd_get_text_from_cmd(command, SectionContext::MainSection, |text| {
            !text.to_str().is_empty()
        })
    };
    if available != Some(true) {
        return Err(unknown(format!(
            "command {} is not currently available",
            command.get()
        )));
    }
    // Re-enters `Hook::call` for our own actions; no locks are held here.
    reaper.main_on_command_ex(command, 0, ProjectContext::CurrentProject);
    Ok(RanAction {
        command_id: command.get(),
    })
}

pub struct Hook;

/// Sees actions run from the main section, including `Main_OnCommand`.
impl HookCommand for Hook {
    fn call(command: CommandId, _flag: i32) -> bool {
        dispatch(command)
    }
}

/// Sees actions triggered by key/MIDI/OSC; custom actions only arrive here.
impl HookCommand2 for Hook {
    fn call(
        _section: SectionContext,
        command: CommandId,
        _value_change: ActionValueChange,
        _window: WindowContext,
    ) -> bool {
        dispatch(command)
    }
}

fn dispatch(command: CommandId) -> bool {
    if OPEN_DOCS.get() == Some(&command) {
        if !crate::docs::open() {
            log!("the API reference isn't installed; reinstall ReaSock from ReaPack");
        }
        return true;
    }
    let target = with_state(|state| {
        let action = state.actions.get(&command)?;
        let connection = state.connections.get(&action.conn)?;
        Some((
            action.conn,
            connection.outbox.clone(),
            action.id.clone(),
            action.command_name.clone(),
        ))
    });
    let Some((conn, outbox, id, command_name)) = target else {
        return false;
    };
    let params = ActionTriggered {
        id,
        command: format!("_{command_name}"),
        context: action_context(),
    };
    deliver(conn, &outbox, protocol::notification("action.triggered", &params));
    true
}

/// Selected items when an action runs, capped like collection notifications.
fn action_context() -> ActionContext {
    let (count, items) =
        model::selected_items_page(0, collection::DEFAULT_LIMIT, model::Extras::default());
    ActionContext {
        truncated: count > items.len(),
        selected_items: items,
        selected_item_count: count,
    }
}

fn require_events(params: &SubscriptionParams) -> Result<(), RpcError> {
    if params.events.is_empty() {
        return Err(RpcError::invalid_params("events must not be empty"));
    }
    Ok(())
}

pub fn subscribe(conn: ConnId, params: SubscriptionParams) -> Result<Subscriptions, RpcError> {
    require_events(&params)?;
    let mut requested = Vec::new();
    for subscription in &params.events {
        let event = subscription.event();
        let options = match subscription {
            Subscription::WithOptions {
                options: Some(options),
                ..
            } => {
                if !event.is_collection() {
                    return Err(RpcError::invalid_params(format!(
                        "{} takes no options",
                        event.as_str()
                    )));
                }
                Options::try_from(options).map_err(|message| {
                    RpcError::invalid_params(format!("{}: {message}", event.as_str()))
                })?
            }
            _ => Options::default(),
        };
        requested.push((event, options));
    }
    with_state(|state| {
        let connection = state
            .connections
            .get_mut(&conn)
            .ok_or_else(|| RpcError::internal("unknown connection"))?;
        for (event, options) in requested {
            // New subscriptions, and changed options, start with a full picture.
            if connection.subscriptions.insert(event, options) != Some(options) {
                connection.pending_initial.insert(event);
            }
        }
        Ok(Subscriptions {
            events: connection.subscriptions.keys().copied().collect(),
        })
    })
}

pub fn unsubscribe(conn: ConnId, params: SubscriptionParams) -> Result<Subscriptions, RpcError> {
    require_events(&params)?;
    with_state(|state| {
        let connection = state
            .connections
            .get_mut(&conn)
            .ok_or_else(|| RpcError::internal("unknown connection"))?;
        for subscription in &params.events {
            connection.subscriptions.remove(&subscription.event());
            connection.pending_initial.remove(&subscription.event());
        }
        Ok(Subscriptions {
            events: connection.subscriptions.keys().copied().collect(),
        })
    })
}

/// Runs a call and records its main-thread time for `debug.stats`.
fn timed_call(conn: ConnId, method: &str, params: protocol::Params) -> Result<serde_json::Value, RpcError> {
    let started = std::time::Instant::now();
    let result = api::call(conn, method, params);
    let elapsed = started.elapsed();
    // Only after the call: `debug.stats` itself takes this lock.
    lock(&TRACKER)
        .get_or_insert_with(Tracker::default)
        .stats
        .record_call(method, elapsed);
    result
}

pub fn debug_stats(params: DebugStatsParams) -> DebugStats {
    let mut tracker = lock(&TRACKER);
    let tracker = tracker.get_or_insert_with(Tracker::default);
    let stats = tracker.stats.report();
    if params.reset.unwrap_or(false) {
        tracker.stats = Default::default();
    }
    stats
}

/// Sends changed state to subscribers, and current state to new subscribers.
fn poll_events() {
    let started = std::time::Instant::now();
    type Wanted = Vec<(EventName, bool, Options)>;
    let subscribers: Vec<(ConnId, Outbox, Wanted)> = with_state(|state| {
        state
            .connections
            .iter_mut()
            .filter(|(_, connection)| !connection.subscriptions.is_empty())
            .map(|(&conn, connection)| {
                let wanted = connection
                    .subscriptions
                    .iter()
                    .map(|(&event, &options)| {
                        (event, connection.pending_initial.contains(&event), options)
                    })
                    .collect();
                connection.pending_initial.clear();
                (conn, connection.outbox.clone(), wanted)
            })
            .collect()
    });
    let wanted: BTreeSet<EventName> = subscribers
        .iter()
        .flat_map(|(_, _, events)| events.iter().map(|(event, _, _)| *event))
        .collect();
    let wanted: Vec<EventName> = wanted.into_iter().collect();
    let mut tracker = lock(&TRACKER);
    let tracker = tracker.get_or_insert_with(Tracker::default);
    // Still called with nothing wanted, so stale snapshots are forgotten.
    let changed = tracker.poll(&wanted);
    if wanted.is_empty() {
        return;
    }
    // Serialize once per distinct rendering, however many connections share it.
    let mut messages: HashMap<(EventName, bool, Options), String> = HashMap::new();
    for (conn, outbox, events) in subscribers {
        for (event, initial, options) in events {
            if !(initial || changed.contains(&event)) {
                continue;
            }
            let key = (event, initial, options);
            if !messages.contains_key(&key) {
                let Some(message) = tracker.message(event, initial, options) else {
                    continue;
                };
                messages.insert(key, message);
            }
            let message = &messages[&key];
            tracker.stats.record_send(event, message.len());
            deliver(conn, &outbox, message.clone());
        }
    }
    tracker.stats.record_tick(started.elapsed());
}

// ---------------------------------------------------------------------------
// Local connections, for ReaScripts (see `lua`)

/// A connection opened from inside REAPER. Its messages arrive through
/// `poll_local` instead of a socket.
struct Local {
    inbox: Receiver<String>,
    last_used: Instant,
}

static LOCALS: Mutex<Option<HashMap<ConnId, Local>>> = Mutex::new(None);
/// Above any id the WebSocket server will hand out, and still fits a Lua int.
static NEXT_LOCAL: AtomicU64 = AtomicU64::new(1 << 30);
/// Scripts can stop without closing their connection; reclaim it after this.
const LOCAL_IDLE: Duration = Duration::from_secs(10);

fn with_locals<R>(f: impl FnOnce(&mut HashMap<ConnId, Local>) -> R) -> R {
    f(lock(&LOCALS).get_or_insert_with(HashMap::new))
}

/// Marks a local connection as in use. False if it doesn't exist.
fn touch_local(conn: ConnId) -> bool {
    with_locals(|locals| match locals.get_mut(&conn) {
        Some(local) => {
            local.last_used = Instant::now();
            true
        }
        None => false,
    })
}

/// Handles one JSON-RPC text for `conn`. No lock is held while it runs: an
/// action it runs may start a script that calls back into ReaSock.
fn handle_local(conn: ConnId, text: &str) -> Option<String> {
    protocol::handle_text(text, |method, params| timed_call(conn, method, params))
}

fn error_reply(code: i64, message: &str) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": { "code": code, "message": message },
    })
    .to_string()
}

/// Opens a local connection and initializes it as `client`.
pub fn open_local(client: &str) -> Result<ConnId, String> {
    let conn = NEXT_LOCAL.fetch_add(1, Ordering::Relaxed);
    let (sender, inbox) = mpsc::channel();
    let outbox = Outbox::unbounded(sender);
    handle_inbound(Inbound::Connected { conn, outbox });
    with_state(|state| {
        if let Some(connection) = state.connections.get_mut(&conn) {
            connection.local = true;
        }
    });
    with_locals(|locals| {
        let last_used = Instant::now();
        locals.insert(conn, Local { inbox, last_used })
    });
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": protocol::PROTOCOL_VERSION,
            "client": { "name": client },
        },
    });
    let reply = handle_local(conn, &request.to_string()).unwrap_or_default();
    let reply: serde_json::Value = serde_json::from_str(&reply).unwrap_or_default();
    if let Some(message) = reply["error"]["message"].as_str() {
        close_local(conn);
        return Err(message.to_owned());
    }
    log!("conn {conn}: local connection opened");
    Ok(conn)
}

/// Runs one method on a local connection and returns the JSON-RPC response.
pub fn call_local(conn: ConnId, method: &str, params: &str) -> String {
    if !touch_local(conn) {
        return error_reply(-32600, "unknown connection; call ReaSock_Open first");
    }
    let params = if params.trim().is_empty() {
        serde_json::Value::Object(Default::default())
    } else {
        match serde_json::from_str(params) {
            Ok(params) => params,
            Err(error) => return error_reply(-32700, &format!("params: {error}")),
        }
    };
    let request = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    handle_local(conn, &request.to_string()).unwrap_or_default()
}

/// Handles any JSON-RPC text on a local connection; replies are queued for
/// `poll_local`. False if the connection doesn't exist.
pub fn send_local(conn: ConnId, text: &str) -> bool {
    if !touch_local(conn) {
        return false;
    }
    if let Some(reply) = handle_local(conn, text) {
        send(conn, reply);
    }
    true
}

/// The next queued message for a local connection, or an empty string.
pub fn poll_local(conn: ConnId) -> String {
    with_locals(|locals| {
        let Some(local) = locals.get_mut(&conn) else {
            return String::new();
        };
        local.last_used = Instant::now();
        local.inbox.try_recv().unwrap_or_default()
    })
}

pub fn close_local(conn: ConnId) {
    if with_locals(|locals| locals.remove(&conn)).is_some() {
        disconnect(conn);
        log!("conn {conn}: local connection closed");
    }
}

fn close_idle_locals() {
    let idle: Vec<ConnId> = with_locals(|locals| {
        locals
            .iter()
            .filter(|(_, local)| local.last_used.elapsed() > LOCAL_IDLE)
            .map(|(&conn, _)| conn)
            .collect()
    });
    for conn in idle {
        log!("conn {conn}: idle local connection");
        close_local(conn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(method: &str, params: serde_json::Value) -> String {
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string()
    }

    fn play(generation: u64) -> String {
        call(
            "audition.play",
            serde_json::json!({
                "session": "s", "generation": generation, "path": "/a.wav",
                "startSec": 0, "endSec": 1, "loop": false, "gain": 1,
            }),
        )
    }

    /// Indices superseded among `texts`, with the lease at high water 0.
    fn superseded(texts: &[String]) -> Vec<usize> {
        let calls: Vec<_> = texts
            .iter()
            .enumerate()
            .filter_map(|(index, text)| {
                let (call, session, id) = audition_call(text)?;
                Some((index, 7, call, session, id))
            })
            .collect();
        let mut found: Vec<usize> = superseded_among(&calls, |_, _| Some(0)).into_keys().collect();
        found.sort();
        found
    }

    #[test]
    fn a_later_valid_play_supersedes() {
        let seek = call("audition.seek", serde_json::json!({ "session": "s", "generation": 1, "positionSec": 0.5 }));
        assert_eq!(superseded(&[play(1), seek, play(2)]), vec![0, 1]);
    }

    #[test]
    fn malformed_later_calls_supersede_nothing() {
        let bad_gain = play(2).replace("\"gain\":1", "\"gain\":7");
        let unknown_field = play(2).replace("\"loop\":false", "\"loop\":false,\"x\":1");
        let no_id = play(2).replace("\"id\":1,", "");
        let null_id = play(2).replace("\"id\":1", "\"id\":null");
        let wrong_version = play(2).replace("\"2.0\"", "\"1.0\"");
        let bad_range = play(2).replace("\"endSec\":1", "\"endSec\":0");
        let bad_stop = call("audition.stop", serde_json::json!({ "session": "s" }));
        for later in [bad_gain, unknown_field, no_id, null_id, wrong_version, bad_range, bad_stop] {
            assert!(audition_call(&later).is_none(), "{later}");
            assert_eq!(superseded(&[play(1), later.clone()]), Vec::<usize>::new(), "{later}");
        }
    }

    #[test]
    fn a_stale_later_play_supersedes_nothing() {
        let calls = [play(7), play(5)];
        let calls: Vec<_> = calls
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let (call, session, id) = audition_call(text).unwrap();
                (index, 7, call, session, id)
            })
            .collect();
        assert!(superseded_among(&calls, |_, _| Some(5)).is_empty());
    }

    #[test]
    fn stop_and_close_fence_earlier_work() {
        let stop = call("audition.stop", serde_json::json!({ "session": "s", "generation": 1 }));
        assert_eq!(superseded(&[play(1), stop, play(2)]), vec![0]);
        let close = call("audition.close", serde_json::json!({ "session": "s" }));
        assert_eq!(superseded(&[play(1), play(2), close]), vec![0, 1]);
    }

    #[test]
    fn calls_on_a_session_not_owned_are_left_alone() {
        let calls: Vec<_> = [play(1), play(2)]
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let (call, session, id) = audition_call(text).unwrap();
                (index, 7, call, session, id)
            })
            .collect();
        assert!(superseded_among(&calls, |_, _| None).is_empty());
    }

    #[test]
    fn delivery_survives_torn_down_thread_storage() {
        use std::sync::atomic::AtomicBool;
        static TORN_DOWN: AtomicBool = AtomicBool::new(false);
        static FINISHED: AtomicBool = AtomicBool::new(false);

        fn gone() -> Outbox {
            let (sender, receiver) = mpsc::channel();
            drop(receiver);
            Outbox::unbounded(sender)
        }

        /// Delivers from a thread-local destructor, after `SLOW` is gone, as
        /// can happen on Windows while the DLL unloads.
        struct Late;
        impl Drop for Late {
            fn drop(&mut self) {
                TORN_DOWN.store(SLOW.try_with(|_| ()).is_err(), Ordering::SeqCst);
                deliver(7, &gone(), "late".into());
                drop_slow_connections();
                FINISHED.store(true, Ordering::SeqCst);
            }
        }
        thread_local! {
            static LATE: Late = const { Late };
        }

        std::thread::spawn(|| {
            LATE.with(|_| ());
            // While the storage lives, a failed delivery is still noted.
            deliver(7, &gone(), "now".into());
            assert_eq!(SLOW.with_borrow(|slow| slow.clone()), vec![7]);
        })
        .join()
        .expect("no panic");
        assert!(TORN_DOWN.load(Ordering::SeqCst), "the storage was torn down first");
        assert!(FINISHED.load(Ordering::SeqCst));
    }
}
