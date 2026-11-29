//! WebIDL backend for the Handl codegen pipeline (ADR-0113, PL-004).

use handl_plugin_codegen::{
    AnySource, Arg, CodegenError, CodegenRegistry, CodegenRequest, CodegenSourceDef, CodegenTarget,
    DocSource, EmitContext, EnumConst, Field, Function, Record, SdkgenModule, Source, Typedef,
    erase_source, pick_doc,
};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

mod config;
mod mdn;
mod parser;

pub use config::WebIdlConfig;
pub use mdn::MdnDocSource;
use parser::{AstDef, Member, Type};

/// Register the `webidl` codegen target on `reg` (ADR-0128 §0.1, PL-004):
/// source `webidl` plus the target record `(source: "webidl", emitter:
/// "hnl-file")` — the emitter resolves by name through the registry, so
/// this module never crate-depends on it. `webidl` takes no
/// `--include`/`--exclude` filters (`source_filters: false` keeps the
/// CLI-level rejection).
pub fn register(reg: &mut CodegenRegistry) {
    reg.register_source(CodegenSourceDef {
        name: "webidl",
        make: make_source,
    });
    reg.register_target(CodegenTarget {
        name: "webidl",
        source: "webidl",
        emitter: "hnl-file",
        source_filters: false,
        docs: Some(apply_docs),
        spec_input: None,
    });
}

fn make_source(req: &CodegenRequest<'_>) -> Result<Box<dyn AnySource>, String> {
    let config = match req.config {
        Some(path) => WebIdlConfig::load(path)?,
        None => WebIdlConfig::default(),
    };
    let mut backend = WebIdlBackend::new(req.target.map(str::to_string));
    // `includes:` paths are relative to the config file's dir.
    if let Some(cfg_dir) = req.config.and_then(Path::parent) {
        for inc in &config.includes {
            backend.add_include_spec(cfg_dir.join(inc));
        }
    }
    Ok(erase_source(backend))
}

fn apply_docs(req: &CodegenRequest<'_>, module: &mut SdkgenModule) -> Result<(), String> {
    let config = match req.config {
        Some(path) => WebIdlConfig::load(path)?,
        None => WebIdlConfig::default(),
    };
    // Persistent MDN cache under the request's `cache_dir` (PL-004
    // side-effect policy — deliberately outside the output tree);
    // falls back to the legacy `output.parent()/.mdn-cache.json` when
    // the request provides none. Repeat regens skip the network for
    // known keys (misses cached too).
    let cache_path = req
        .cache_dir
        .map(|d| d.join(".mdn-cache.json"))
        .unwrap_or_else(|| {
            req.output
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(".mdn-cache.json")
        });
    let mdn = MdnDocSource::with_disk_cache(cache_path);
    WebIdlBackend::apply_docs(module, &config, Some(&mdn));
    Ok(())
}

/// WebIDL parser backend.
pub struct WebIdlBackend {
    target: Option<String>,
    /// Supplementary spec files whose `interface mixin` definitions are
    /// visible to `X includes Y` resolution. Their own interfaces,
    /// records, typedefs, and constants are not emitted.
    include_specs: Vec<PathBuf>,
}

impl WebIdlBackend {
    /// Create a new WebIDL backend with an optional target (defaults to `browser`).
    pub fn new(target: Option<String>) -> Self {
        Self {
            target,
            include_specs: Vec::new(),
        }
    }

    /// Register a supplementary spec for cross-spec mixin resolution.
    pub fn add_include_spec(&mut self, path: impl Into<PathBuf>) {
        self.include_specs.push(path.into());
    }

    fn default_target() -> String {
        "browser".into()
    }

    /// Layer `docs:` overrides and an optional external [`DocSource`]
    /// (e.g. [`MdnDocSource`]) over comments captured from the spec. Per
    /// slot: override > in-source comment > external lookup. Keys are
    /// `Interface.member` c_decls (snake `interface_member` and port
    /// `InterfaceMember` spellings also match overrides), `Interface`,
    /// `Interface.field`, and typedef/constant names.
    ///
    /// When `external_docs` is not `false` (the default) and no `source`
    /// is supplied, an [`MdnDocSource`] is auto-created and consulted.
    ///
    /// An associated function (not a method) so the target's registry
    /// `docs` hook can run it without a constructed backend — ADR-0128
    /// §0.1 keeps the config at the call site.
    pub fn apply_docs(
        module: &mut SdkgenModule,
        config: &WebIdlConfig,
        source: Option<&dyn DocSource>,
    ) {
        let docs = &config.docs;
        // Respect `external_docs: false` — skip external lookup entirely.
        // Otherwise auto-create an MDN source if the caller gave none.
        let fallback = if config.external_docs != Some(false) && source.is_none() {
            Some(MdnDocSource::new())
        } else {
            None
        };
        let src: Option<&dyn DocSource> = if config.external_docs == Some(false) {
            None
        } else {
            source.or_else(|| fallback.as_ref().map(|s| s as &dyn DocSource))
        };
        // Warm the source for every key the loops below will query —
        // `DocSource::prefetch` lets network sources (MDN) fetch the
        // whole batch concurrently instead of one blocking GET per
        // slot. Only keys `pick_doc` would actually resolve externally
        // are collected: slots with an in-source comment or a `docs:`
        // override never reach the source.
        if let Some(source) = src {
            prefetch_docs(source, module, docs);
        }
        for f in &mut module.functions {
            // `Intf.member` c_decls map to MDN member pages; callback
            // c_decls (`callback Name(...)`) have no page.
            let external =
                (f.c_decl.contains('.') && !f.c_decl.contains(' ')).then_some(f.c_decl.as_str());
            pick_doc(
                &mut f.doc,
                docs,
                &[&f.c_decl, &f.name, &f.port_name],
                src,
                external,
            );
        }
        for r in &mut module.records {
            pick_doc(&mut r.doc, docs, &[&r.name], src, Some(&r.name));
            for f in &mut r.fields {
                let key = format!("{}.{}", r.name, f.name);
                pick_doc(&mut f.doc, docs, &[&key], src, Some(&key));
            }
        }
        for t in &mut module.typedefs {
            pick_doc(&mut t.doc, docs, &[&t.name], None, None);
        }
        for c in &mut module.enum_constants {
            pick_doc(&mut c.doc, docs, &[&c.name], None, None);
        }
    }
}

/// Collect the external doc keys the `apply_docs` loops will hand to
/// `pick_doc`'s `DocSource` — mirroring its gating exactly (external
/// lookup only runs when the slot is empty and no override key hits)
/// — dedupe them, and warm `source` in one [`DocSource::prefetch`]
/// batch. Must run before the mutation loops borrow `module`.
fn prefetch_docs(source: &dyn DocSource, module: &SdkgenModule, docs: &HashMap<String, String>) {
    // `pick_doc` reaches the external source iff the slot is still
    // empty and none of the override keys matched `docs:`.
    fn needs_external(
        slot: &Option<String>,
        override_keys: &[&str],
        docs: &HashMap<String, String>,
    ) -> bool {
        slot.is_none() && !override_keys.iter().any(|k| docs.contains_key(*k))
    }
    let mut keys: Vec<String> = Vec::new();
    for f in &module.functions {
        // Same gate as the loop below: dotted, space-free c_decls only.
        if f.c_decl.contains('.')
            && !f.c_decl.contains(' ')
            && needs_external(&f.doc, &[&f.c_decl, &f.name, &f.port_name], docs)
        {
            keys.push(f.c_decl.clone());
        }
    }
    for r in &module.records {
        if needs_external(&r.doc, &[&r.name], docs) {
            keys.push(r.name.clone());
        }
        for f in &r.fields {
            let key = format!("{}.{}", r.name, f.name);
            if needs_external(&f.doc, &[&key], docs) {
                keys.push(key);
            }
        }
    }
    keys.sort();
    keys.dedup();
    let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    source.prefetch(&refs);
}

impl Source<SdkgenModule> for WebIdlBackend {
    /// Lift a `.webidl` spec into [`SdkgenModule`]. Pure: reads the spec
    /// (and `includes:` specs) from disk, writes nothing. The spec path
    /// comes from `EmitContext::spec_path`; `source_url` is stamped as
    /// provenance (`--- source:` headers downstream).
    fn parse(&self, req: &EmitContext) -> Result<SdkgenModule, CodegenError> {
        let path = req.spec_path.as_deref().ok_or_else(|| {
            CodegenError::Parse("webidl source requires EmitContext::spec_path".into())
        })?;
        let src = std::fs::read_to_string(path)
            .map_err(|e| CodegenError::Parse(format!("failed to read {}: {e}", path.display())))?;
        let (defs, mut diags) = parser::parse_webidl(&src);

        let mut module = SdkgenModule::default();
        module.client_package = "js".into();
        module.backend_id = "webidl".into();
        module.target = self
            .target
            .clone()
            .unwrap_or_else(WebIdlBackend::default_target);
        module.library = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("module")
            .to_string();
        module.module = module.library.clone();
        // WebIDL records never reference each other by name (foreign
        // types map to `Handle`), so each interface can be its own file.
        module.per_record_files = true;

        // `A includes B;` pairs graft the mixin's members onto the
        // target interface below; they aren't definitions themselves.
        let mut includes: Vec<(String, String)> = Vec::new();
        // Merge partials of the same kind and name.
        let mut by_key: HashMap<(String, &'static str), AstDef> = HashMap::new();
        for def in defs {
            if let AstDef::Includes { target, mixin } = &def {
                includes.push((target.clone(), mixin.clone()));
                continue;
            }
            let key = (def.name().to_string(), def.kind());
            match by_key.get_mut(&key) {
                Some(existing) => existing.merge(def, &mut diags),
                None => {
                    by_key.insert(key, def);
                }
            }
        }

        // Graft each mixin's members onto its includers. Members the
        // target already declares are not duplicated.
        let mut mixin_members: HashMap<String, Vec<Member>> = by_key
            .values()
            .filter_map(|d| match d {
                AstDef::Mixin { name, members, .. } => Some((name.clone(), members.clone())),
                _ => None,
            })
            .collect();
        // Supplementary specs contribute mixin definitions *and* graft
        // targets: an `includes` whose interface lives in another spec
        // (storage.idl's `Navigator includes NavigatorStorage`, where
        // `Navigator` is html.idl's) grafts onto the foreign interface and
        // emits the augmented record in this package. Primary-spec defs
        // win on a name collision.
        let mut include_interfaces: HashMap<String, Vec<Member>> = HashMap::new();
        let mut include_includes: Vec<(String, String)> = Vec::new();
        for inc in &self.include_specs {
            match std::fs::read_to_string(inc) {
                Ok(src) => {
                    let (inc_defs, inc_diags) = parser::parse_webidl(&src);
                    for d in inc_diags {
                        diags.push(format!("{}: {d}", inc.display()));
                    }
                    for d in inc_defs {
                        match d {
                            AstDef::Mixin { name, members, .. } => {
                                mixin_members.entry(name).or_insert(members);
                            }
                            // Merge partials like the primary `by_key` pass —
                            // `interface Navigator` + `partial interface
                            // Navigator` contribute one member set.
                            AstDef::Interface { name, members, .. } => {
                                let entry = include_interfaces.entry(name).or_default();
                                for m in members {
                                    let dup = member_name(&m).is_some_and(|n| {
                                        entry.iter().any(|e| member_name(e) == Some(n))
                                    });
                                    if !dup {
                                        entry.push(m);
                                    }
                                }
                            }
                            // The supplementary spec's own augmentations —
                            // html.idl builds `Navigator` almost entirely
                            // through `Navigator includes NavigatorID` etc.
                            AstDef::Includes { target, mixin } => {
                                include_includes.push((target, mixin));
                            }
                            _ => {}
                        }
                    }
                }
                Err(e) => diags.push(format!(
                    "failed to read include spec {}: {e}",
                    inc.display()
                )),
            }
        }
        // Graft supplementary-spec `includes` onto supplementary interfaces so
        // foreign targets arrive complete (NavigatorID/Language/… onto
        // Navigator) before the primary pass consumes them.
        for (target, mixin) in include_includes {
            let (Some(members), Some(target_members)) = (
                mixin_members.get(&mixin),
                include_interfaces.get_mut(&target),
            ) else {
                continue;
            };
            for m in members {
                let dup = member_name(m)
                    .is_some_and(|n| target_members.iter().any(|t| member_name(t) == Some(n)));
                if !dup {
                    target_members.push(m.clone());
                }
            }
        }
        for (target, mixin) in includes {
            let Some(members) = mixin_members.get(&mixin) else {
                diags.push(format!("includes: mixin {mixin} not found (on {target})"));
                continue;
            };
            // Foreign target: pull the interface from an include spec into
            // `by_key` so the augmented record emits in this package.
            if let Some(inc_members) = include_interfaces.get(&target) {
                by_key
                    .entry((target.clone(), "interface"))
                    .or_insert_with(|| AstDef::Interface {
                        name: target.clone(),
                        base: None,
                        members: inc_members.clone(),
                        partial: false,
                        doc: None,
                    });
            }
            let Some(target_members) = by_key
                .get_mut(&(target.clone(), "interface"))
                .and_then(AstDef::members_mut)
            else {
                diags.push(format!(
                    "includes: {target} is not an interface in this spec"
                ));
                continue;
            };
            for m in members {
                let dup = member_name(m)
                    .is_some_and(|n| target_members.iter().any(|t| member_name(t) == Some(n)));
                if !dup {
                    target_members.push(m.clone());
                }
            }
        }

        let mut records: BTreeMap<String, Record> = BTreeMap::new();
        let mut functions: BTreeMap<(String, String), Function> = BTreeMap::new();
        let mut typedefs: BTreeMap<String, Typedef> = BTreeMap::new();
        let mut enum_constants = Vec::new();

        for def in by_key.into_values() {
            match def {
                container @ (AstDef::Interface { .. }
                | AstDef::Mixin { .. }
                | AstDef::Dictionary { .. }) => {
                    // Instance containers (interfaces and mixins) get
                    // receiver-aware operations and `on*` event-handler
                    // registrations; dictionaries carry data members only.
                    let instance_ctx =
                        matches!(container, AstDef::Interface { .. } | AstDef::Mixin { .. });
                    let (name, members, doc) = match &container {
                        AstDef::Interface {
                            name, members, doc, ..
                        }
                        | AstDef::Mixin {
                            name, members, doc, ..
                        }
                        | AstDef::Dictionary {
                            name, members, doc, ..
                        } => (name, members, doc),
                        _ => unreachable!(),
                    };
                    let name = name.clone();
                    let doc = doc.clone();
                    let mut fields = Vec::new();
                    for m in members {
                        if let Some(field) = member_to_field(m) {
                            fields.push(field);
                        }
                    }
                    records.insert(
                        name.clone(),
                        Record {
                            name: name.clone(),
                            fields,
                            size: 0,
                            align: 0,
                            doc,
                        },
                    );
                    for m in members {
                        if let Some(f) = member_to_function(&name, m, instance_ctx) {
                            functions.insert((name.clone(), f.name.clone()), f);
                        }
                        if instance_ctx && let Some(f) = attribute_to_function(&name, m) {
                            functions.insert((name.clone(), f.name.clone()), f);
                        }
                    }
                }
                AstDef::Namespace { name, members, .. } => {
                    for m in &members {
                        if let Some(f) = member_to_function(&name, m, false) {
                            functions.insert((name.clone(), f.name.clone()), f);
                        }
                    }
                }
                AstDef::Enum { name, values, .. } => {
                    for (i, v) in values.iter().enumerate() {
                        enum_constants.push(EnumConst {
                            name: format!("{name}_{}", to_pascal(&v.name)),
                            value: i as i64,
                            doc: v.doc.clone(),
                        });
                    }
                }
                AstDef::Typedef { name, ty, doc } => {
                    let (port, descriptor) = map_type(&ty);
                    typedefs.insert(
                        name.clone(),
                        Typedef {
                            name,
                            port,
                            descriptor,
                            doc,
                        },
                    );
                }
                AstDef::Callback {
                    name,
                    return_ty,
                    args,
                    doc,
                    ..
                } => {
                    if let Some(f) = callback_to_function(&name, &return_ty, &args, doc) {
                        functions.insert((name.clone(), f.name.clone()), f);
                    }
                }
                AstDef::Includes { .. } | AstDef::Skip(_) => {}
            }
        }

        module.records = records.into_values().collect();
        module.typedefs = typedefs.into_values().collect();
        module.functions = functions.into_values().collect();
        enum_constants.sort_by(|a, b| a.name.cmp(&b.name));
        module.enum_constants = enum_constants;
        module.diagnostics = diags;
        module.source = req.source_url.clone();
        Ok(module)
    }
}

impl WebIdlBackend {
    /// Convenience wrapper for direct/test use — the pipeline entry
    /// point is [`Source::parse`] over an [`EmitContext`].
    pub fn parse_header(&self, path: &Path) -> Result<SdkgenModule, CodegenError> {
        self.parse(&EmitContext::new().with_spec_path(path))
    }
}

/// The declared name of a member, when it has one (constructors and
/// skipped members are anonymous).
fn member_name(m: &Member) -> Option<&str> {
    match m {
        Member::Const { name, .. }
        | Member::Attribute { name, .. }
        | Member::DictionaryField { name, .. }
        | Member::Operation { name, .. } => Some(name),
        Member::Constructor { .. } | Member::Skip(_) => None,
    }
}

fn member_to_field(m: &Member) -> Option<Field> {
    // A member whose name failed to parse (`expect_ident` yields "")
    // must never reach the emitter — a nameless field serializes as
    // `: <type>` and fails `hnl typecheck`. The parser already logged a
    // diagnostic; skip the member like any other unparsable one.
    match m {
        Member::Attribute { name, .. } | Member::DictionaryField { name, .. }
            if name.is_empty() =>
        {
            return None;
        }
        _ => {}
    }
    match m {
        Member::Attribute {
            name,
            ty,
            readonly,
            doc,
        } => {
            let (port, descriptor) = map_type(ty);
            Some(Field {
                name: name.clone(),
                port,
                descriptor,
                offset: 0,
                size: 0,
                ptr_depth: 0,
                is_const: *readonly,
                doc: doc.clone(),
            })
        }
        Member::DictionaryField { name, ty, doc, .. } => {
            let (port, descriptor) = map_type(ty);
            Some(Field {
                name: name.clone(),
                port,
                descriptor,
                offset: 0,
                size: 0,
                ptr_depth: 0,
                is_const: false,
                doc: doc.clone(),
            })
        }
        _ => None,
    }
}

/// `instance_ctx` marks interface/mixin members: non-static operations
/// gain a leading `self` receiver arg whose descriptor carries the
/// `recv:` marker the `hnl-file` emitter turns into `js.invoke`; static
/// operations and namespace members stay receiver-less (`js.call` on
/// the interface/namespace object). Constructors return the constructed
/// interface (`Handle`/`js_object`) so adapters can chain off the new
/// instance — the emitter maps `Interface.constructor` to `js.construct`.
fn member_to_function(intf: &str, m: &Member, instance_ctx: bool) -> Option<Function> {
    let ctor_ret = Type::Handle(intf.to_string());
    let (op_name, return_ty, args, doc) = match m {
        Member::Operation {
            name,
            return_ty,
            args,
            doc,
            ..
        } => (name.clone(), return_ty, args, doc.clone()),
        Member::Constructor { args, doc } => ("constructor".into(), &ctor_ret, args, doc.clone()),
        _ => return None,
    };
    // Same guard as `member_to_field`: an operation whose name failed
    // to parse would emit `_`-suffixed garbage ports.
    if op_name.is_empty() {
        return None;
    }
    let snake = to_snake(&op_name);
    let full_name = format!("{}_{}", to_snake(intf), snake);
    let port_name = format!("{}{}", to_pascal(intf), to_pascal(&to_snake(&op_name)));
    let c_decl = format!("{}.{}", intf, op_name);
    let mut f = build_function(&full_name, port_name, return_ty, args, c_decl, doc);
    // Instance (non-static) operations dispatch on a receiver — mark the
    // leading `self` arg so the emitter peels it into `js.invoke`'s
    // receiver slot instead of marshalling it as a call argument.
    if instance_ctx
        && !matches!(m, Member::Constructor { .. })
        && !matches!(
            m,
            Member::Operation {
                is_static: true,
                ..
            }
        )
    {
        let recv = receiver_name(&f.port_args);
        f.port_args.insert(
            0,
            Arg {
                name: recv,
                port: "Handle".into(),
            },
        );
        f.arg_descriptors.insert(0, "recv:js_object".into());
    }
    Some(f)
}

/// Pick a receiver arg name that doesn't collide with the operation's
/// own parameters (`self`, then `self_`, `self__`, …).
fn receiver_name(args: &[Arg]) -> String {
    let mut name = "self".to_string();
    while args.iter().any(|a| a.name == name) {
        name.push('_');
    }
    name
}

/// Whether `ty` spells an event-handler callback type — the WebIDL
/// `attribute EventHandler on<event>` pattern. The attribute's type is
/// written as the (typedef'd) callback name, so the check is on the
/// spelled base name: `EventHandler`, any `*EventHandler` typedef
/// (`OnErrorEventHandler`, `OnBeforeUnloadEventHandler`, …), or the
/// `*EventHandlerNonNull` callback names typedefs resolve through.
fn is_event_handler_type(ty: &Type) -> bool {
    let base = match ty {
        Type::Nullable(inner) => inner.as_ref(),
        t => t,
    };
    match base {
        Type::Handle(name) => {
            name == "EventHandler"
                || name.ends_with("EventHandler")
                || name.ends_with("EventHandlerNonNull")
        }
        _ => false,
    }
}

/// `on<event>` event-handler attributes (`attribute EventHandler
/// onmessage`) become listener-registration functions: `(self, handler)`
/// where `self` carries the `recv:` marker and `handler`'s descriptor
/// carries `handler:<event>` — the `hnl-file` emitter turns the pair
/// into a `js.on(self, "<event>", handler)` call. Data attributes stay
/// record fields only (there is no `js.get`/`js.set` op to accessor
/// them through yet).
fn attribute_to_function(intf: &str, m: &Member) -> Option<Function> {
    let Member::Attribute { name, ty, doc, .. } = m else {
        return None;
    };
    if !name.starts_with("on") || name.len() <= 2 || !is_event_handler_type(ty) {
        return None;
    }
    let event = name[2..].to_string();
    let snake = to_snake(name);
    let full_name = format!("{}_{}", to_snake(intf), snake);
    let port_name = format!("{}{}", to_pascal(intf), to_pascal(&snake));
    let c_decl = format!("{}.{}", intf, name);
    Some(Function {
        name: full_name,
        port_name,
        port_args: vec![
            Arg {
                name: "self".into(),
                port: "Handle".into(),
            },
            Arg {
                name: "handler".into(),
                port: "Handle".into(),
            },
        ],
        arg_descriptors: vec!["recv:js_object".into(), format!("handler:{event}")],
        return_port: "Handle".into(),
        ret_descriptor: "js_object".into(),
        out_struct: None,
        variadic: false,
        errno_guard: true,
        c_decl,
        doc: doc.clone(),
    })
}

fn callback_to_function(
    name: &str,
    return_ty: &Type,
    args: &[parser::Argument],
    doc: Option<String>,
) -> Option<Function> {
    let port_name = to_pascal(&to_snake(name));
    let c_decl = format!(
        "callback {}({})",
        name,
        args.iter()
            .map(|a| a.name.clone())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Some(build_function(
        &to_snake(name),
        port_name,
        return_ty,
        args,
        c_decl,
        doc,
    ))
}

fn build_function(
    name: &str,
    port_name: String,
    return_ty: &Type,
    args: &[parser::Argument],
    c_decl: String,
    doc: Option<String>,
) -> Function {
    let mut port_args = Vec::new();
    let mut arg_descriptors = Vec::new();
    let mut variadic = false;
    for a in args {
        let (port, descriptor) = map_type(&a.ty);
        if a.variadic {
            variadic = true;
        }
        port_args.push(Arg {
            name: a.name.clone(),
            port,
        });
        arg_descriptors.push(descriptor);
    }
    let (return_port, ret_descriptor) = map_type(return_ty);
    Function {
        name: name.to_string(),
        port_name,
        port_args,
        arg_descriptors,
        return_port,
        ret_descriptor,
        out_struct: None,
        variadic,
        errno_guard: true,
        c_decl,
        doc,
    }
}

fn map_type(t: &Type) -> (String, String) {
    match t {
        Type::Void | Type::Undefined => ("()".into(), "void".into()),
        Type::Bool => ("Bool".into(), "bool".into()),
        Type::I8 => ("Int".into(), "i8".into()),
        Type::U8 => ("Nat".into(), "u8".into()),
        Type::I16 => ("Int".into(), "i16".into()),
        Type::U16 => ("Nat".into(), "u16".into()),
        Type::I32 => ("Int".into(), "i32".into()),
        Type::U32 => ("Nat".into(), "u32".into()),
        Type::I64 => ("Int".into(), "i64".into()),
        Type::U64 => ("Nat".into(), "u64".into()),
        Type::F32 => ("Float".into(), "f32".into()),
        Type::F64 => ("Float".into(), "f64".into()),
        Type::String => ("String".into(), "js_string".into()),
        Type::Bytes => ("Bytes".into(), "js_bytes".into()),
        Type::Any
        | Type::Object
        | Type::Promise(_)
        | Type::Sequence(_)
        | Type::Record(_, _)
        | Type::Nullable(_)
        | Type::Union(_)
        | Type::Handle(_) => ("Handle".into(), "js_object".into()),
    }
}

fn to_snake(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c == '.' || c == '-' || c == ' ' || c == '_' {
            out.push('_');
        } else if c.is_uppercase() {
            if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            for lc in c.to_lowercase() {
                out.push(lc);
            }
        } else {
            out.push(c);
        }
    }
    out.trim_matches('_').to_string()
}

fn to_pascal(s: &str) -> String {
    let mut out = String::new();
    let mut cap = true;
    for c in s.chars() {
        if c == '_' || c == '.' || c == '-' || c == ' ' {
            cap = true;
        } else if cap {
            for uc in c.to_uppercase() {
                out.push(uc);
            }
            cap = false;
        } else {
            out.push(c);
        }
    }
    out
}
