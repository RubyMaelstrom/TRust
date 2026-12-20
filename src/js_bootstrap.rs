//! Platform source shared by the build and the runtime override.

pub(crate) const PRELUDE: &str = concat!(
    include_str!("js_webgl.js"),
    "\n",
    include_str!("js_web_animations.js"),
    "\n",
    include_str!("js_media_streams.js"),
    "\n",
    include_str!("js_typed_om.js"),
    "\n",
    include_str!("js_platform.js"),
    "\n",
    include_str!("service_worker/client.js"),
    "\n",
    include_str!("js_touch.js")
);

/// Wrap a platform bootstrap (Window or worker prelude) so that it owns the host boundary
/// privately. Every TRust host binding is captured into a lexical binding of one enclosing
/// function before the bootstrap runs. Remove those properties in reverse
/// creation order while they are still at the end of the global property
/// list (ECMA-262 OrdinaryOwnPropertyKeys). This avoids shifting hundreds of
/// public interfaces once per binding in each child Window. After installation
/// every remaining `__`-prefixed global (configuration and rendezvous values) and the
/// engine's Test262 `$262` host object are deleted. `ShadowRealm` (a TC39 proposal no browser
/// exposes) is removed as well: every Realm it creates carries the engine's `$262` and `print`
/// hooks, which author script must not reach. No author script can run before this
/// completes, so page and worker code never observe the host boundary: the global surface is
/// the standard one, and only the platform's closures and the native host retain capabilities.
/// The enclosed code is strict, so author callbacks cannot walk `Function.prototype.caller`
/// or `arguments` into platform frames (ECMA-262 #sec-forbidden-extensions).
/// Native code reaches each Realm's control object through the host-rooted `controls` slot.
pub(crate) fn private_bootstrap(source: &str) -> String {
    let names: Vec<_> = crate::js_host_boundary::HOST_BOUNDARY_SIGNATURES
        .iter()
        .map(|(name, _)| *name)
        .collect();
    format!(
        "(function () {{\n\
         \"use strict\";\n\
         const {{ {captures} }} = globalThis;\n\
         {{\n\
          const bindings = new Set([{keys}]);\n\
          const properties = Object.getOwnPropertyNames(globalThis);\n\
          for (let i = properties.length - 1; i >= 0; --i) {{\n\
             const key = properties[i];\n\
             if (bindings.has(key)) Reflect.deleteProperty(globalThis, key);\n\
          }}\n\
         }}\n\
         {source}\n\
         ;for (const name of Object.getOwnPropertyNames(globalThis))\n\
         \x20   if (name.slice(0, 2) === \"__\") Reflect.deleteProperty(globalThis, name);\n\
         Reflect.deleteProperty(globalThis, \"$262\");\n\
         Reflect.deleteProperty(globalThis, \"ShadowRealm\");\n\
         }})();\n",
        captures = names.join(", "),
        keys = names
            .iter()
            .map(|name| format!("{name:?}"))
            .collect::<Vec<_>>()
            .join(", "),
    )
}
