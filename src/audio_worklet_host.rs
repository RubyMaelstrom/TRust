//! AudioWorkletGlobalScope (Web Audio 1.1, local
//! WebAudio/web-audio-api@2047f16, #AudioWorklet): a TRust JS engine that lives
//! on its BaseAudioContext's rendering thread.
//!
//! The control thread builds a [`Factory`] with what the scope needs of its
//! document (the module fetch settings and the page's MessagePort registry);
//! the rendering thread calls it with the first `addModule()`. The scope is
//! the worker platform plus the worklet layer (`js_audio_worklet.js`), whose
//! control methods this module calls: module evaluation (HTML #fetch-a-
//! worklet-script-graph through the page's module fetch, with destination
//! semantics of a module script), processor construction
//! (#invoking-processor-constructor), and process() once per render quantum.
//! MessagePort messages for the scope wake the rendering thread, which runs
//! them as the context's associated task queue.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use super::message_port_host::Wake;
use super::{
    Ctx, Dom, EvalError, HostState, ModuleFetchEnvironment, RealmClock, Value, ValueKind,
    eval_trust_js_worker_setup, install_trust_js_worker_boundary, module_dependency_loader,
    trust_js_worker_internal_call, value_string,
};
use crate::webaudio::bus::Bus;
use crate::webaudio::worklet::{Call, Factory, ProcessorError, Setup, Worklet};

/// The scope's module fetch settings: those of the document whose
/// BaseAudioContext owns it.
struct Launch {
    page: url::Url,
    cookie_context: crate::http::CookieContext,
    handle: tokio::runtime::Handle,
    cache: Arc<crate::http::PageCache>,
    fetched: Arc<std::sync::atomic::AtomicUsize>,
    environment: ModuleFetchEnvironment,
    registry: Arc<std::sync::Mutex<super::message_port_host::Registry>>,
    secure_context: bool,
    #[cfg(test)]
    cross_origin_isolated: bool,
}

/// The factory for the AudioWorkletGlobalScope of a context created by the
/// calling realm, or `None` without a network (no module can be fetched).
pub(super) fn factory<'s>(ctx: &mut Ctx<'s>) -> Option<Factory> {
    let context = ctx.host_job_context();
    let page = super::request_context_url(ctx, context);
    let cookie_context = super::cookie_context_for_id(ctx, context);
    let environment = ModuleFetchEnvironment::of(ctx, context);
    let state = ctx.host_mut::<HostState>()?;
    let network = state.network.as_ref()?;
    let launch = Launch {
        secure_context: crate::http::potentially_trustworthy(&page),
        page,
        cookie_context,
        handle: network.handle.clone(),
        cache: network.cache.clone(),
        fetched: network.fetched.clone(),
        environment,
        registry: state.message_ports.registry.clone(),
        #[cfg(test)]
        cross_origin_isolated: state.test_hooks.cross_origin_isolated,
    };
    Some(Box::new(move |setup: Setup| {
        AudioWorkletScope::new(launch, setup).map(|scope| Box::new(scope) as Box<dyn Worklet>)
    }))
}

fn worklet_prelude_snapshot() -> Result<&'static [u8], String> {
    static SNAPSHOT: std::sync::OnceLock<Result<Vec<u8>, String>> = std::sync::OnceLock::new();
    match SNAPSHOT.get_or_init(|| {
        trust_js::compile_host_snapshot(&crate::js::private_bootstrap(
            crate::js::audio_worklet_prelude(),
        ))
    }) {
        Ok(snapshot) => Ok(snapshot.as_slice()),
        Err(error) => Err(error.clone()),
    }
}

struct AudioWorkletScope {
    engine: trust_js::Engine,
    launch: Launch,
    /// Modules already evaluated (#dom-worklet-addmodule reuses the module
    /// responses map: a module runs once per scope).
    modules: HashSet<String>,
}

impl AudioWorkletScope {
    fn new(launch: Launch, setup: Setup) -> Result<Self, String> {
        let clock = Rc::new(RealmClock::new());
        let mut state = HostState::new(Rc::new(RefCell::new(Dom::new())), clock.clone());
        state.base = launch.page.clone();
        state.blobs = launch.environment.blobs.clone();
        state.message_ports.registry = launch.registry.clone();
        let waker = setup.waker.clone();
        state.message_ports.wake = Wake::Callback(Arc::new(move || waker()));
        let mut engine = trust_js::Engine::new();
        // WorkletGlobalScope rejects dynamic imports before fetching.
        engine
            .set_dynamic_import_hooks(|_, _, _| None, |_, _| trust_js::embed::ImportAction::Reject);
        // HTML #hostgetimportmetaproperties: worklets have module bases
        // but no Window import map or resolved module set.
        engine.set_import_meta_resolver(|_, _, base| {
            let base = url::Url::parse(base).ok();
            Box::new(move |specifier| {
                crate::import_maps::url_like(specifier, base.as_ref()?).map(Into::into)
            })
        });
        let engine_clock = clock.clone();
        engine.set_wall_clock(move || engine_clock.now_ms());
        engine
            .op_state()
            .put_retained_memory_with_external_memory(state);
        install_trust_js_worker_boundary(&mut engine);
        let config = format!(
            "globalThis.__worker_cfg = {{ id: 0, name: \"\", type: \"module\", url: {}, ua: {}, \
             navigatorMode: {}, platform: {}, language: {}, languages: [{}, {}], hwc: 1, \
             globalPrivacyControl: false, secureContext: {}, timeOrigin: {}, shared: false, \
             worklet: {{ rate: {}, quantum: {} }} }};",
            serde_json::to_string(launch.page.as_str()).unwrap_or_default(),
            serde_json::to_string(crate::http::user_agent()).unwrap_or_default(),
            serde_json::to_string(crate::http::navigator_compatibility_mode().as_str())
                .unwrap_or_default(),
            serde_json::to_string(crate::http::navigator_platform()).unwrap_or_default(),
            serde_json::to_string(crate::locale::LANGUAGE).unwrap_or_default(),
            serde_json::to_string(crate::locale::LANGUAGES[0]).unwrap_or_default(),
            serde_json::to_string(crate::locale::LANGUAGES[1]).unwrap_or_default(),
            launch.secure_context,
            clock.origin_ms,
            setup.rate,
            setup.quantum,
        );
        #[cfg(test)]
        let config = format!(
            "{config}globalThis.__worker_cfg.crossOriginIsolated = {};",
            launch.cross_origin_isolated
        );
        if !eval_trust_js_worker_setup(&mut engine, &config, "audio worklet configuration")? {
            return Err(String::from("audio worklet setup was interrupted"));
        }
        let snapshot = worklet_prelude_snapshot()?;
        engine.scope(|cx| match cx.eval_snapshot_value_interruptible(snapshot) {
            Err(error) => Err(format!(
                "audio worklet prelude parse error at line {}: {}",
                error.line, error.message
            )),
            Ok(Err(EvalError::Throw(error))) => {
                Err(super::describe_throw(cx, error, "audio worklet prelude"))
            }
            Ok(Err(EvalError::Interrupted(_))) => {
                Err(String::from("audio worklet setup was interrupted"))
            }
            Ok(Ok(_)) => Ok(()),
        })?;
        Ok(Self {
            engine,
            launch,
            modules: HashSet::new(),
        })
    }

    /// Call the worklet layer's control method `name` with `args` (made in the call's
    /// scope), ignoring its result.
    fn notify(&mut self, name: &str, args: impl for<'s> FnOnce(&mut Ctx<'s>) -> Vec<Value<'s>>) {
        self.engine.scope(|cx| {
            let args: trust_js::embed::ValueList = args(cx).into_iter().collect();
            let _ = trust_js_worker_internal_call(cx, name, &args);
        });
    }
}

/// A processor error from the worklet layer's JSON record.
fn processor_error(text: &str) -> ProcessorError {
    let parsed: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    ProcessorError {
        message: parsed["message"].as_str().unwrap_or("").to_string(),
        filename: parsed["filename"].as_str().unwrap_or("").to_string(),
        line: parsed["line"].as_u64().unwrap_or(0) as u32,
        column: parsed["column"].as_u64().unwrap_or(0) as u32,
    }
}

fn thrown<'s>(ctx: &mut Ctx<'s>, error: EvalError<'s>) -> ProcessorError {
    let message = match error {
        EvalError::Throw(value) => super::describe_throw(ctx, value, "audio worklet"),
        EvalError::Interrupted(_) => String::from("the audio worklet was interrupted"),
    };
    ProcessorError {
        message,
        ..Default::default()
    }
}

fn element<'s>(ctx: &mut Ctx<'s>, array: &Value<'s>, index: usize) -> Option<Value<'s>> {
    ctx.member_get(array, &index.to_string()).ok()
}

fn float_bytes(samples: &[f32]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect()
}

impl Worklet for AudioWorkletScope {
    fn add_module(&mut self, url: &str) -> Result<String, String> {
        if self.modules.contains(url) {
            return Ok(String::from("[]"));
        }
        let launch = &self.launch;
        let Ok(trust_js::FetchedModule {
            request_url: resolved,
            response_url,
            source,
        }) = module_dependency_loader(
            &launch.page,
            &launch.cookie_context,
            &launch.handle,
            &launch.cache,
            &launch.fetched,
            None,
            &launch.environment,
            url,
            launch.page.as_str(),
            None,
        )
        else {
            return Err(String::from("AbortError:The module could not be fetched"));
        };
        let (page, cookie_context, handle, cache, fetched, environment) = (
            launch.page.clone(),
            launch.cookie_context.clone(),
            launch.handle.clone(),
            launch.cache.clone(),
            launch.fetched.clone(),
            launch.environment.clone(),
        );
        let failure = Rc::new(std::cell::Cell::new(None));
        let failed = failure.clone();
        let outcome = self.engine.eval_fetched_module_interruptible(
            &source,
            &resolved,
            response_url.as_deref(),
            move |specifier, referrer, module_type| {
                // CSSStyleSheet is not exposed to AudioWorkletGlobalScope
                // (HTML #module-type-allowed).
                if module_type == Some("css") {
                    failed.set(Some(super::ModuleFailure::Resolve));
                    return None;
                }
                let result = module_dependency_loader(
                    &page,
                    &cookie_context,
                    &handle,
                    &cache,
                    &fetched,
                    None,
                    &environment,
                    specifier,
                    referrer,
                    module_type,
                );
                result.map_err(|error| failed.set(Some(error))).ok()
            },
        );
        // HTML #dom-worklet-addmodule: a null graph rejects with
        // AbortError. Failure to resolve sets the script's error to rethrow.
        match failure.get() {
            Some(super::ModuleFailure::Fetch) => {
                return Err(String::from(
                    "AbortError:The imported module could not be fetched",
                ));
            }
            Some(super::ModuleFailure::Attribute) => {
                return Err(String::from("SyntaxError:Unsupported import attribute"));
            }
            Some(super::ModuleFailure::Resolve) => {
                return Err(String::from("TypeError:Cannot resolve module specifier"));
            }
            None => {}
        }
        match outcome {
            // #dom-worklet-addmodule: a script whose error to rethrow is set
            // rejects the promise with it.
            Err(error) => {
                return Err(format!(
                    "SyntaxError:{resolved}:{}: {}",
                    error.line, error.message
                ));
            }
            // A module that does not parse is a script whose error to
            // rethrow is set.
            Ok(trust_js::ExecutionOutcome::Throw { name, message }) if name == "SyntaxError" => {
                return Err(format!("SyntaxError:{message}"));
            }
            // "Run a module script": an exception is reported, not rejected.
            Ok(trust_js::ExecutionOutcome::Throw { name, message }) => {
                eprintln!("trust: audio worklet {resolved}: uncaught {name}: {message}");
            }
            Ok(_) => {}
        }
        self.modules.insert(url.to_string());
        let _ = self.engine.run_microtasks_interruptible();
        Ok(self.engine.scope(
            |cx| match trust_js_worker_internal_call(cx, "workletTake", &[]) {
                Ok(value) => value_string(cx, &value),
                Err(_) => String::from("[]"),
            },
        ))
    }

    fn create(&mut self, node: u32, name: &str, packet: &str) -> Result<(), ProcessorError> {
        self.engine.scope(|cx| {
            let args = [
                Value::Num(f64::from(node)),
                cx.string(name.to_string()),
                cx.string(packet.to_string()),
            ];
            let result = trust_js_worker_internal_call(cx, "workletCreate", &args);
            let _ = cx.run_microtasks_interruptible();
            match result {
                Ok(value) => {
                    let text = value_string(cx, &value);
                    if text.is_empty() {
                        Ok(())
                    } else {
                        Err(processor_error(&text))
                    }
                }
                Err(error) => Err(thrown(cx, error)),
            }
        })
    }

    fn global_port(&mut self, packet: &str) {
        self.notify("workletGlobalPort", |cx| {
            vec![cx.string(packet.to_string())]
        });
    }

    fn process(&mut self, call: Call, outputs: &mut [Bus]) -> Result<bool, ProcessorError> {
        let shape = |counts: &mut dyn Iterator<Item = usize>| {
            counts
                .map(|count| count.to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        let input_counts: Vec<usize> = call
            .inputs
            .iter()
            .map(|input| input.map_or(0, Bus::channels))
            .collect();
        let inputs = shape(&mut input_counts.iter().copied());
        let outputs_shape = shape(&mut call.output_channels.iter().copied());
        let params = shape(&mut call.params.iter().map(|values| values.len()));
        self.engine.scope(|cx| {
            let node = Value::Num(f64::from(call.node));
            let args = [
                node,
                cx.string(inputs),
                cx.string(outputs_shape),
                cx.string(params),
            ];
            let arrays = match trust_js_worker_internal_call(cx, "workletPrepare", &args) {
                Ok(arrays) if arrays.as_obj().is_some() => arrays,
                Ok(_) => return Ok(false),
                Err(error) => return Err(thrown(cx, error)),
            };
            // Inputs, then outputs, then parameters, in the order prepared.
            let mut index = 0;
            for bus in call.inputs.iter().flatten() {
                for channel in 0..bus.channels() {
                    if let Some(array) = element(cx, &arrays, index) {
                        cx.typed_array_set_bytes(&array, &float_bytes(bus.channel(channel)));
                    }
                    index += 1;
                }
            }
            let first_output = index;
            index += call.output_channels.iter().sum::<usize>();
            for values in &call.params {
                if let Some(array) = element(cx, &arrays, index) {
                    cx.typed_array_set_bytes(&array, &float_bytes(values));
                }
                index += 1;
            }
            let result = match trust_js_worker_internal_call(cx, "workletRun", &[node]) {
                Ok(value) => value,
                Err(error) => return Err(thrown(cx, error)),
            };
            let active = match result.kind() {
                ValueKind::Bool(active) => active,
                ValueKind::Obj(_) => {
                    let text = match cx.member_get(&result, "error") {
                        Ok(value) => value_string(cx, &value),
                        Err(_) => String::new(),
                    };
                    return Err(processor_error(&text));
                }
                _ => false,
            };
            let mut index = first_output;
            for (output, &channels) in outputs.iter_mut().zip(&call.output_channels) {
                for channel in 0..channels {
                    if let Some(array) = element(cx, &arrays, index)
                        && let Some(bytes) = cx.typed_array_bytes(&array)
                    {
                        let target = output.channel_mut(channel);
                        for (sample, chunk) in target.iter_mut().zip(bytes.as_chunks::<4>().0) {
                            *sample = f32::from_le_bytes(*chunk);
                        }
                    }
                    index += 1;
                }
            }
            Ok(active)
        })
    }

    fn release(&mut self, node: u32) {
        self.notify("workletRelease", |_| vec![Value::Num(f64::from(node))]);
    }

    fn set_time(&mut self, frame: u64) {
        self.notify("workletTime", |_| vec![Value::Num(frame as f64)]);
    }

    fn run_tasks(&mut self) {
        // Port messages (the context's associated task queue), each followed
        // by a microtask checkpoint; bounded so a flood cannot stall audio.
        for _ in 0..64 {
            let ready = self.engine.scope(|cx| {
                matches!(
                    trust_js_worker_internal_call(cx, "hasPortTask", &[]).map(|value| value.kind()),
                    Ok(ValueKind::Bool(true))
                )
            });
            if !ready {
                break;
            }
            self.notify("runPortTask", |_| Vec::new());
            let _ = self.engine.run_microtasks_interruptible();
        }
        let _ = self.engine.run_microtasks_interruptible();
    }

    fn next_job_deadline(&self) -> Option<std::time::Instant> {
        self.engine.next_atomics_wait_deadline()
    }
}
