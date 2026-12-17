//! HTML #script-fetch-options and #hostloadimportedmodule. Fetch options
//! belong to the Script or Module Record, including in a saved function.
//! The policy container is consulted when the request is made.
use super::{Ctx, HostState, ModuleFailure, TrustJsHostTask, TrustJsTaskSender};
use crate::http::{
    CredentialsMode,
    embedding::ContentPolicy,
    script_policy::{Match, RequestPolicy},
};
use crate::referrer_policy::ReferrerPolicy;
use std::collections::HashMap;
use std::sync::Arc;
use trust_js::embed::{OpState, ScriptMetadata};
use url::{Origin, Url};

#[derive(Clone)]
pub(super) struct Options {
    pub credentials: CredentialsMode,
    pub policy: Option<ReferrerPolicy>,
    parser: bool,
    nonce: String,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            credentials: CredentialsMode::SameOrigin,
            policy: None,
            parser: false,
            nonce: String::new(),
        }
    }
}
impl Options {
    pub fn timer(&self) -> Arc<Self> {
        Arc::new(Self {
            parser: false,
            ..self.clone()
        })
    }

    pub fn element(ctx: &mut Ctx<'_>, node: usize, parser: bool) -> Arc<Self> {
        let dom = super::host_dom(ctx);
        let dom = dom.borrow();
        Arc::new(Self {
            credentials: crate::js::element_cors_credentials(dom.attr(node, "crossorigin"), true)
                .unwrap_or(CredentialsMode::SameOrigin),
            policy: dom
                .attr(node, "referrerpolicy")
                .and_then(ReferrerPolicy::parse_attribute),
            parser,
            nonce: dom.script_nonce(node).to_owned(),
        })
    }
    /// #fetch-a-single-module-script overrides only with a recognized
    /// response policy. Each sibling still starts with its parent's options.
    pub fn response(self: &Arc<Self>, headers: &[(String, String)]) -> Arc<Self> {
        match ReferrerPolicy::from_headers(headers) {
            Some(policy) if Some(policy) != self.policy => Arc::new(Self {
                policy: Some(policy),
                ..(**self).clone()
            }),
            _ => self.clone(),
        }
    }
}

/// This slot only spans record creation. TRust JS retains the selected
/// immutable options on the script, with no edge back to the Document.
pub(super) struct Active {
    context: u64,
    root: Arc<Options>,
    modules: HashMap<String, Arc<Options>>,
}

impl Active {
    pub fn enter(
        state: &mut OpState,
        context: u64,
        root: Arc<Options>,
        modules: HashMap<String, Arc<Options>>,
    ) -> Option<Self> {
        let old = state.take::<Self>();
        state.put(Self {
            context,
            root,
            modules,
        });
        old
    }
    pub fn restore(state: &mut OpState, old: Option<Self>) {
        if let Some(old) = old {
            state.put(old)
        } else {
            state.take::<Self>();
        }
    }
    pub fn capture(state: &OpState, context: u64, module: Option<&str>) -> Option<ScriptMetadata> {
        let active = state.get::<Self>()?;
        if active.context != context {
            return None;
        }
        let options = module
            .and_then(|key| active.modules.get(key))
            .unwrap_or(&active.root);
        Some(options.clone())
    }
}

#[derive(Clone, Default)]
pub(super) struct Fetch {
    pub options: Arc<Options>,
    policies: Option<Arc<Policies>>,
    window: bool,
}
struct Policies {
    origin: Origin,
    context: u64,
    lists: Vec<ContentPolicy>,
    events: Option<TrustJsTaskSender>,
}

impl Fetch {
    pub fn new(state: &mut HostState, context: u64, options: Arc<Options>) -> Self {
        let lists = super::environment_policies(state, context);
        Self {
            window: state.worker_self.is_none() && state.service_scope.is_none(),
            options,
            policies: (!lists.is_empty()).then(|| {
                Arc::new(Policies {
                    origin: super::policy_self_origin(state, context),
                    context,
                    lists,
                    events: state.task_events.clone(),
                })
            }),
        }
    }

    pub fn response(&self, headers: &[(String, String)]) -> Self {
        Self {
            options: self.options.response(headers),
            policies: self.policies.clone(),
            window: self.window,
        }
    }

    /// HTML #module-type-allowed also applies to transitive dependencies.
    pub fn allows_type(&self, kind: Option<&str>) -> bool {
        matches!(kind, None | Some("json" | "text")) || (kind == Some("css") && self.window)
    }

    /// HTML #fetch-destination-from-module-type and CSP3
    /// #effective-directive-for-a-request. The initiator remains script,
    /// but the selected module type determines its fetch destination.
    pub fn check_module(
        &self,
        url: &Url,
        integrity: &str,
        kind: Option<&str>,
    ) -> Result<Option<Arc<RequestPolicy>>, ModuleFailure> {
        use crate::http::script_policy::{Directive, Reporter};
        let directive = match kind {
            Some("css") => Directive::Style,
            Some("json" | "text") => Directive::Connect,
            _ => return self.check(url, integrity),
        };
        let Some(p) = &self.policies else {
            return Ok(None);
        };
        let context = p.context;
        let report = p.events.clone().map(|events| -> Reporter {
            Arc::new(move |url, directive, policy| {
                let _ = events.send(TrustJsHostTask::ResourceViolation {
                    context,
                    url: url.to_owned(),
                    directive: directive.name(),
                    policy: policy.clone(),
                });
            })
        });
        let guard = RequestPolicy::resource(
            p.origin.clone(),
            &p.lists,
            directive,
            &self.options.nonce,
            url.as_str(),
            report,
        )
        .map(Arc::new);
        if guard.as_ref().is_some_and(|p| !p.permits(url, false)) {
            return Err(ModuleFailure::Fetch);
        }
        Ok(guard)
    }

    // CSP3 #script-pre-request. Start with the result of import-map
    // resolution. Nonces and integrity can bypass URL matching for one
    // directive without bypassing any other policy or SRI verification.
    pub fn check(
        &self,
        url: &Url,
        integrity: &str,
    ) -> Result<Option<Arc<RequestPolicy>>, ModuleFailure> {
        let Some(p) = &self.policies else {
            return Ok(None);
        };
        let mut blocked = false;
        let mut violations = Vec::new();
        let mut redirects = Vec::new();
        for list in &p.lists {
            let allowed =
                match list.script_request(self.options.parser, &self.options.nonce, integrity) {
                    Match::Allowed => true,
                    Match::Blocked => false,
                    Match::CheckUrl => {
                        redirects.push(list.clone());
                        list.permits_script_url(url, &p.origin, false)
                    }
                };
            if !allowed {
                blocked |= !list.report_only;
                violations.push((list, false));
            }
        }
        if !violations.is_empty()
            && let Some(events) = &p.events
        {
            let _ = events.send(TrustJsHostTask::ModuleViolation {
                context: p.context,
                url: url.to_string(),
                policies: serde_json::to_string(&violations).expect("module policy report"),
            });
        }
        if blocked {
            return Err(ModuleFailure::Fetch);
        }
        Ok((!redirects.is_empty()).then(|| {
            Arc::new(RequestPolicy {
                origin: p.origin.clone(),
                lists: redirects,
                target: crate::http::script_policy::Target::Script,
            })
        }))
    }
}
