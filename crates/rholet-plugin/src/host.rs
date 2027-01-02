use crate::{
    catalog::{Entry, PluginSpec},
    modules::PluginModules,
    ops::Resources,
    transpile::transpile,
};
use futures_util::{FutureExt, future::BoxFuture};
use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Function, Module, Object, Promise, Runtime};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    any::Any,
    cell::{Cell, RefCell},
    collections::HashMap,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::{AbortHandle, LocalSet, spawn_local},
};
use tokio_util::sync::CancellationToken;

const PRELUDE: &str = include_str!("prelude.js");
const ABORT_GRACE: Duration = Duration::from_secs(3);
const JS_STACK: usize = 1024 * 1024;
const THREAD_STACK: usize = 4 * JS_STACK;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct PluginError {
    #[serde(default = "PluginError::default_name")]
    pub name: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
}

impl PluginError {
    fn default_name() -> String {
        "Error".into()
    }
    pub fn new(message: impl ToString) -> Self {
        Self {
            name: Self::default_name(),
            message: message.to_string(),
            retryable: false,
        }
    }
    pub fn aborted() -> Self {
        Self {
            name: "AbortError".into(),
            message: "aborted".into(),
            retryable: false,
        }
    }
    pub fn is_abort(&self) -> bool {
        self.name == "AbortError"
    }
}

impl From<std::io::Error> for PluginError {
    fn from(e: std::io::Error) -> Self {
        Self::new(e)
    }
}

impl From<serde_json::Error> for PluginError {
    fn from(e: serde_json::Error) -> Self {
        Self::new(e)
    }
}

fn panic_error(payload: Box<dyn Any + Send>) -> PluginError {
    let detail = if let Some(message) = payload.downcast_ref::<&str>() {
        *message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message
    } else {
        "unknown panic"
    };
    PluginError {
        name: "PanicError".into(),
        message: format!("the plugin runtime panicked: {detail}"),
        retryable: false,
    }
}

pub type OpResult<T = Value> = Result<T, PluginError>;

pub trait HostOps: Send + Sync + 'static {
    fn call(self: Arc<Self>, plugin: String, op: String, args: Value) -> BoxFuture<'static, OpResult>;
    fn call_sync(&self, plugin: &str, op: &str, args: Value) -> OpResult;
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub memory: usize,
    pub busy: Duration,
}

enum Command {
    Load {
        spec: Box<PluginSpec>,
        info: Value,
        reply: oneshot::Sender<OpResult<()>>,
    },
    Unload {
        name: String,
        reply: oneshot::Sender<()>,
    },
    Invoke {
        plugin: String,
        handler: u32,
        args: String,
        cancel: CancellationToken,
        reply: oneshot::Sender<OpResult>,
    },
}

#[derive(Clone)]
pub struct PluginHost {
    commands: mpsc::UnboundedSender<Command>,
}

impl PluginHost {
    pub fn spawn(cwd: PathBuf, limits: Limits, ops: Arc<dyn HostOps>) -> std::io::Result<Self> {
        let (commands, mut inbox) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("plugins".into())
            .stack_size(THREAD_STACK)
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
                let runtime = runtime.expect("the plugin thread needs a runtime");
                LocalSet::new().block_on(&runtime, async move {
                    let engine = Rc::new(Engine::new(cwd, limits, ops));
                    while let Some(command) = inbox.recv().await {
                        spawn_local(engine.clone().handle(command));
                    }
                });
            })?;
        Ok(Self { commands })
    }

    async fn send<T>(&self, command: impl FnOnce(oneshot::Sender<T>) -> Command) -> OpResult<T> {
        let gone = || PluginError::new("the plugin thread has stopped");
        let (reply, answer) = oneshot::channel();
        self.commands.send(command(reply)).map_err(|_| gone())?;
        answer.await.map_err(|_| gone())
    }

    pub async fn load(&self, spec: PluginSpec, info: Value) -> OpResult<()> {
        self.send(|reply| Command::Load {
            spec: Box::new(spec),
            info,
            reply,
        })
        .await?
    }

    pub async fn unload(&self, name: &str) -> OpResult<()> {
        self.send(|reply| Command::Unload {
            name: name.into(),
            reply,
        })
        .await
    }

    pub async fn invoke(
        &self,
        plugin: &str,
        handler: u32,
        args: Value,
        cancel: CancellationToken,
    ) -> OpResult {
        self.invoke_serialized(plugin, handler, args.to_string(), cancel)
            .await
    }

    pub async fn invoke_serialized(
        &self,
        plugin: &str,
        handler: u32,
        args: String,
        cancel: CancellationToken,
    ) -> OpResult {
        self.send(|reply| Command::Invoke {
            plugin: plugin.into(),
            handler,
            args,
            cancel,
            reply,
        })
        .await?
    }
}

struct Engine {
    runtime: Runtime,
    plugins: RefCell<HashMap<String, Rc<Instance>>>,
    ops: Arc<dyn HostOps>,
    cwd: PathBuf,
    busy: Duration,
    entered: Rc<Cell<Instant>>,
    interrupted: Rc<Cell<bool>>,
}

struct Instance {
    name: String,
    context: Context,
    next_call: Cell<u32>,
    calls: RefCell<HashMap<u32, oneshot::Sender<OpResult>>>,
    ops: RefCell<HashMap<u32, AbortHandle>>,
    resources: Resources,
}

impl Instance {
    fn fail_calls(&self, error: &PluginError) {
        for (_, reply) in self.calls.borrow_mut().drain() {
            let _ = reply.send(Err(error.clone()));
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.ops.get_mut().drain().for_each(|(_, op)| op.abort());
    }
}

impl Engine {
    fn new(cwd: PathBuf, limits: Limits, ops: Arc<dyn HostOps>) -> Self {
        let runtime = Runtime::new().expect("QuickJS starts");
        runtime.set_memory_limit(limits.memory);
        runtime.set_max_stack_size(JS_STACK);
        runtime.set_loader(PluginModules, PluginModules);
        let entered = Rc::new(Cell::new(Instant::now()));
        let interrupted = Rc::new(Cell::new(false));
        runtime.set_interrupt_handler(Some(Box::new({
            let (entered, interrupted) = (entered.clone(), interrupted.clone());
            move || {
                let over = entered.get().elapsed() > limits.busy;
                interrupted.set(interrupted.get() || over);
                over
            }
        })));
        Self {
            runtime,
            plugins: Default::default(),
            ops,
            cwd,
            busy: limits.busy,
            entered,
            interrupted,
        }
    }

    async fn handle(self: Rc<Self>, command: Command) {
        match command {
            Command::Load { spec, info, reply } => {
                let result = self.load(*spec, info).await;
                let _ = reply.send(result);
            }
            Command::Unload { name, reply } => {
                if let Some(instance) = self.plugins.borrow_mut().remove(&name) {
                    instance.calls.borrow_mut().clear();
                    instance.ops.borrow_mut().drain().for_each(|(_, op)| op.abort());
                }
                self.runtime.run_gc();
                let _ = reply.send(());
            }
            Command::Invoke {
                plugin,
                handler,
                args,
                cancel,
                reply,
            } => {
                let instance = self.plugins.borrow().get(&plugin).cloned();
                let _ = reply.send(match instance {
                    Some(instance) => self.invoke(&instance, handler, args, cancel).await,
                    None => Err(PluginError::new(format!("plugin {plugin} is not loaded"))),
                });
            }
        }
    }

    fn enter<R>(&self, instance: &Instance, f: impl FnOnce(Ctx<'_>) -> R) -> R {
        self.entered.set(Instant::now());
        self.interrupted.set(false);
        let result = instance.context.with(|ctx| {
            let result = f(ctx.clone());
            while let Err(e) = ctx.drain_jobs() {
                match e.into_value(&ctx) {
                    Ok(error) if error.is_uncatchable_error() => self.stopped(instance, &error),
                    error => tracing::warn!(plugin = instance.name, "a job failed: {error:?}"),
                }
            }
            result
        });
        if self.interrupted.get() {
            let error = PluginError::new(format!(
                "plugin {} was interrupted after running for {}s without yielding",
                instance.name,
                self.busy.as_secs_f32()
            ));
            tracing::error!("{error}");
            instance.fail_calls(&error);
        }
        result
    }

    /// An error that JavaScript cannot catch, such as running out of memory, ends its code
    /// without settling the promises that calls wait for.
    fn stopped(&self, instance: &Instance, error: &rquickjs::Value<'_>) {
        if self.interrupted.get() {
            return;
        }
        let reason = error.as_exception().and_then(|e| e.message()).unwrap_or_default();
        let error = PluginError::new(format!("plugin {} was stopped: {reason}", instance.name));
        tracing::error!("{error}");
        instance.fail_calls(&error);
    }

    async fn load(self: &Rc<Self>, spec: PluginSpec, info: Value) -> OpResult<()> {
        let name = spec.manifest.name.clone();
        let (path, source) = match &spec.entry {
            Entry::Embedded(code) => (
                PathBuf::from(format!("/builtin/{name}/index.ts")),
                code.to_string(),
            ),
            Entry::File(path) => (path.clone(), std::fs::read_to_string(path)?),
        };
        let code = transpile(&path, &source).map_err(PluginError::new)?;
        let instance = Rc::new(Instance {
            name: name.clone(),
            context: Context::full(&self.runtime).map_err(PluginError::new)?,
            next_call: Cell::new(1),
            calls: Default::default(),
            ops: Default::default(),
            resources: Resources::new(self.cwd.clone()),
        });
        let (reply, loaded) = oneshot::channel();
        instance.calls.borrow_mut().insert(0, reply);
        self.enter(&instance, |ctx| {
            self.install(&ctx, &instance)
                .and_then(|()| evaluate(&ctx, &path, code, info))
                .catch(&ctx)
                .map_err(PluginError::new)
        })?;
        self.plugins.borrow_mut().insert(name.clone(), instance);
        let result = loaded
            .await
            .unwrap_or_else(|_| Err(PluginError::new("the plugin was unloaded")));
        if result.is_err() {
            self.plugins.borrow_mut().remove(&name);
        }
        result.map(drop)
    }

    fn install(self: &Rc<Self>, ctx: &Ctx<'_>, instance: &Rc<Instance>) -> rquickjs::Result<()> {
        let host = Object::new(ctx.clone())?;
        let weak = || (Rc::downgrade(self), Rc::downgrade(instance));

        let (engine, plugin) = weak();
        host.set(
            "op",
            Function::new(ctx.clone(), move |id: u32, name: String, args: String| {
                if let (Some(engine), Some(plugin)) = (engine.upgrade(), plugin.upgrade()) {
                    engine.start_op(&plugin, id, name, args);
                }
            }),
        )?;
        let (engine, plugin) = weak();
        host.set(
            "opSync",
            Function::new(ctx.clone(), move |name: String, args: String| {
                let result = match (engine.upgrade(), plugin.upgrade()) {
                    (Some(engine), Some(plugin)) => serde_json::from_str(&args)
                        .map_err(PluginError::from)
                        .and_then(|args| match name.as_str() {
                            "resource.close" => plugin.resources.close(args),
                            _ => engine.ops.call_sync(&plugin.name, &name, args),
                        }),
                    _ => Err(PluginError::aborted()),
                };
                match result {
                    Ok(value) => json!({"ok": value}),
                    Err(error) => json!({"error": error}),
                }
                .to_string()
            }),
        )?;
        let (_, plugin) = weak();
        host.set(
            "cancel",
            Function::new(ctx.clone(), move |id: u32| {
                if let Some(op) = plugin.upgrade().and_then(|p| p.ops.borrow_mut().remove(&id)) {
                    op.abort();
                }
            }),
        )?;
        let (_, plugin) = weak();
        host.set(
            "complete",
            Function::new(ctx.clone(), move |id: u32, ok: bool, body: String| {
                if let Some(reply) = plugin.upgrade().and_then(|p| p.calls.borrow_mut().remove(&id)) {
                    let _ = reply.send(decode(ok, &body));
                }
            }),
        )?;
        ctx.globals().set("__host", host)?;
        ctx.eval::<(), _>(PRELUDE)
    }

    fn start_op(self: &Rc<Self>, instance: &Rc<Instance>, id: u32, name: String, args: String) {
        let engine = Rc::downgrade(self);
        let weak = Rc::downgrade(instance);
        let local = instance.resources.clone();
        let (ops, plugin) = (self.ops.clone(), instance.name.clone());
        let task = spawn_local(async move {
            let operation = async move {
                match serde_json::from_str(&args) {
                    Err(e) => Err(e.into()),
                    Ok(args) => match local.call(&name, args).await {
                        Ok(result) => result,
                        Err(args) => ops.call(plugin, name, args).await,
                    },
                }
            };
            let result = AssertUnwindSafe(operation)
                .catch_unwind()
                .await
                .unwrap_or_else(|panic| Err(panic_error(panic)));
            let (Some(engine), Some(instance)) = (engine.upgrade(), weak.upgrade()) else {
                return;
            };
            instance.ops.borrow_mut().remove(&id);
            let (ok, body) = match result {
                Ok(value) => (true, value.to_string()),
                Err(error) => (false, json!(error).to_string()),
            };
            engine.call_bridge(&instance, "settle", (id, ok, body));
        });
        instance.ops.borrow_mut().insert(id, task.abort_handle());
    }

    fn call_bridge<A>(&self, instance: &Instance, function: &str, args: A)
    where
        A: for<'js> rquickjs::function::IntoArgs<'js>,
    {
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            self.enter(instance, |ctx| {
                let result = ctx
                    .globals()
                    .get::<_, Object>("__bridge")
                    .and_then(|b| b.get::<_, Function>(function))
                    .and_then(|f| f.call::<_, ()>(args));
                match result.catch(&ctx) {
                    Err(CaughtError::Exception(e)) => self.stopped(instance, &e),
                    Err(e) => tracing::warn!(plugin = instance.name, "{function} failed: {e}"),
                    Ok(()) => {}
                }
            });
        }));
        if let Err(panic) = result {
            let error = panic_error(panic);
            tracing::error!(plugin = instance.name, "{error}");
            instance.fail_calls(&error);
        }
    }

    async fn invoke(
        &self,
        instance: &Rc<Instance>,
        handler: u32,
        args: String,
        cancel: CancellationToken,
    ) -> OpResult {
        let id = instance.next_call.get();
        instance.next_call.set(id + 1);
        let (reply, mut answer) = oneshot::channel();
        instance.calls.borrow_mut().insert(id, reply);
        self.call_bridge(instance, "invoke", (id, handler, args));
        let gone = |_| PluginError::new(format!("plugin {} was unloaded", instance.name));
        tokio::select! {
            biased;
            result = &mut answer => return result.map_err(gone)?,
            () = cancel.cancelled() => self.call_bridge(instance, "abort", (id,)),
        }
        match tokio::time::timeout(ABORT_GRACE, answer).await {
            Ok(result) => result.map_err(gone)?,
            Err(_) => {
                instance.calls.borrow_mut().remove(&id);
                Err(PluginError::aborted())
            }
        }
    }
}

fn evaluate(ctx: &Ctx<'_>, path: &Path, code: String, info: Value) -> rquickjs::Result<()> {
    let bridge: Object = ctx.globals().get("__bridge")?;
    let module = Module::declare(ctx.clone(), path.to_string_lossy().into_owned(), code)?;
    let (module, evaluated): (_, Promise) = module.eval()?;
    bridge
        .get::<_, Function>("start")?
        .call((evaluated, module.namespace()?, info.to_string()))
}

fn decode(ok: bool, body: &str) -> OpResult {
    match ok {
        true => Ok(serde_json::from_str(body)?),
        false => Err(serde_json::from_str(body).unwrap_or_else(|_| PluginError::new(body))),
    }
}
