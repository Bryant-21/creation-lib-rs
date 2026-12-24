//! Lowering from the AST to an ABC block, written against the *AVM2 Overview*, not from another compiler's
//! source. Structural choices that could be checked against `WeaponCND.swf` (a HUDFramework widget the engine
//! loads) were, and are marked below.
//!
//! Anything that cannot be emitted completely is refused with a diagnostic: a class that misses an interface
//! method or drops a method fails silently in the player, which is worse than a compile error.

use std::collections::{HashMap, HashSet};

use crate::abc::code::{CodeBuilder, Op};
use crate::abc::file::*;
use crate::abc::pool::{ConstantPool, NsKind};
use crate::ast::*;
use crate::diag::{Diagnostic, Result, Span, Stage};
use crate::types::{
    DISPLAY_NUMBERS, Numeric, TOP_LEVEL_TYPES, binary_numeric, builtin_super, declared_numeric,
    merged_numeric, split_qualified,
};

/// Scope depth once the script initialiser has pushed the global object, before any ancestor.
const SCRIPT_INIT_SCOPE_DEPTH: u32 = 1;
const GLOBAL_SCOPE_DEPTH: u32 = SCRIPT_INIT_SCOPE_DEPTH + 1;

struct Resolver {
    imports: HashMap<String, String>,
    wildcards: Vec<String>,
    /// Simple name to qualified name, for classes declared in this file.
    declared: HashMap<String, String>,
    package: String,
    ancestors: HashMap<String, String>,
}

impl Resolver {
    fn build(package: &Package) -> Result<Self> {
        let mut imports = HashMap::new();
        let mut wildcards = Vec::new();
        for import in &package.imports {
            if import.wildcard {
                wildcards.push(import.name.joined());
                continue;
            }
            let simple = import.name.last().to_string();
            let pkg = import.name.package();
            if let Some(previous) = imports.insert(simple.clone(), pkg.clone())
                && previous != pkg
            {
                return Err(Diagnostic::new(
                    Stage::Codegen,
                    format!(
                        "`{simple}` is imported from both `{previous}` and `{pkg}`; \
                         qualify the name to disambiguate"
                    ),
                    import.span,
                ));
            }
        }
        let mut declared = HashMap::new();
        for class in &package.classes {
            let qualified = if package.name.is_empty() {
                class.name.clone()
            } else {
                format!("{}.{}", package.name, class.name)
            };
            declared.insert(class.name.clone(), qualified);
        }
        Ok(Self {
            imports,
            wildcards,
            declared,
            package: package.name.clone(),
            ancestors: HashMap::new(),
        })
    }

    fn resolve(&self, name: &DottedName) -> Result<String> {
        if name.parts.len() > 1 {
            return Ok(name.joined());
        }
        let simple = name.last();
        if let Some(q) = self.declared.get(simple) {
            return Ok(q.clone());
        }
        if let Some(pkg) = self.imports.get(simple) {
            return Ok(if pkg.is_empty() {
                simple.to_string()
            } else {
                format!("{pkg}.{simple}")
            });
        }
        if TOP_LEVEL_TYPES.contains(&simple) || self.ancestors.contains_key(simple) {
            return Ok(simple.to_string());
        }
        let hint = if self.wildcards.is_empty() {
            format!("add `import <package>.{simple};` or write the name in full")
        } else {
            format!(
                "it may come from the wildcard import{} {}, which this phase cannot \
                 expand without a type registry — import `{simple}` by name instead",
                if self.wildcards.len() == 1 { "" } else { "s" },
                self.wildcards
                    .iter()
                    .map(|w| format!("`{w}.*`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        Err(Diagnostic::unsupported(
            format!("cannot resolve type `{simple}`: {hint}"),
            name.span,
        ))
    }
}

/// Ancestors of `qualified`, from `Object` down to and including `qualified`. The script initialiser pushes
/// one scope per entry, so the length of this list is the class's captured scope depth minus the global scope.
fn ancestor_chain(
    qualified: &str,
    _declared: &HashMap<String, ClassDecl>,
    resolver: &Resolver,
    span: Span,
) -> Result<Vec<String>> {
    let mut chain = Vec::new();
    let mut at = qualified.to_string();
    loop {
        if chain.len() > 64 {
            return Err(Diagnostic::codegen(
                format!("inheritance cycle reaching `{at}`"),
                span,
            ));
        }
        chain.push(at.clone());
        if at == "Object" {
            break;
        }
        let next = if let Some(sup) = builtin_super(&at) {
            sup.to_string()
        } else if let Some(parent) = resolver.ancestors.get(&at) {
            parent.clone()
        } else {
            return Err(Diagnostic::unsupported(
                format!(
                    "base class `{at}` has no known ancestry. A class's script initialiser \
                     must push one scope per ancestor, so the chain has to be known before \
                     the class can be emitted — extend a type this phase knows, or declare \
                     the base class in the same file"
                ),
                span,
            ));
        };
        at = next;
    }
    chain.reverse();
    Ok(chain)
}

/// Order classes so that every type a class depends on is already published. `newclass` resolves a class's
/// base and interface list when it runs, so a type must be defined before anything that extends or implements
/// it; getting it wrong fails at load time rather than here.
fn definition_order<'a>(
    entries: &[(usize, &'a ClassDecl)],
    packages: &[&Package],
    resolvers: &[Resolver],
) -> Result<Vec<(usize, &'a ClassDecl)>> {
    let names: HashSet<String> = entries
        .iter()
        .map(|&(file, decl)| qualify(packages[file], &decl.name))
        .collect();

    // Only types declared here can be undefined at the wrong moment; anything
    // else is already resolvable from the runtime's global scope.
    let mut deps: Vec<Vec<String>> = Vec::with_capacity(entries.len());
    for &(file, decl) in entries {
        let own = qualify(packages[file], &decl.name);
        let mut needs = Vec::new();
        for name in decl.extends.iter().chain(decl.implements.iter()) {
            let qualified = resolvers[file].resolve(name)?;
            if names.contains(&qualified) && qualified != own {
                needs.push(qualified);
            }
        }
        deps.push(needs);
    }

    let mut ordered = Vec::with_capacity(entries.len());
    let mut placed: HashSet<String> = HashSet::new();
    while ordered.len() < entries.len() {
        let mut progressed = false;
        for (index, &(file, decl)) in entries.iter().enumerate() {
            let own = qualify(packages[file], &decl.name);
            if placed.contains(&own) {
                continue;
            }
            if deps[index].iter().all(|d| placed.contains(d)) {
                placed.insert(own);
                ordered.push((file, decl));
                progressed = true;
            }
        }
        if !progressed {
            let stuck: Vec<String> = entries
                .iter()
                .map(|&(file, decl)| qualify(packages[file], &decl.name))
                .filter(|n| !placed.contains(n))
                .collect();
            return Err(Diagnostic::codegen(
                format!(
                    "circular dependency between {} — a type cannot be defined before itself",
                    stuck.join(", ")
                ),
                entries[0].1.span,
            ));
        }
    }
    Ok(ordered)
}

fn qualify(package: &Package, name: &str) -> String {
    if package.name.is_empty() {
        name.to_string()
    } else {
        format!("{}.{}", package.name, name)
    }
}

/// Verify that a class satisfies every interface it declares. AVM2 builds the interface method table from the
/// class's own method traits, so an `implements` without a matching public method yields a widget that loads
/// and then does nothing.
///
/// The interface must be declared in the same compilation unit, as `WeaponCND.swf` does with its own copy of
/// `hudframework.IHUDWidget`; an interface with unknown members cannot be checked.
fn check_implements(
    decl: &ClassDecl,
    declared: &HashMap<String, ClassDecl>,
    resolver: &Resolver,
) -> Result<()> {
    for name in &decl.implements {
        let qualified = resolver.resolve(name)?;
        let Some(interface) = declared.get(&qualified) else {
            return Err(Diagnostic::unsupported(
                format!(
                    "interface `{qualified}` is not declared in this file, so the methods \
                     `{}` must implement cannot be checked. Compile the interface's source \
                     into the same file — a shipping HUDFramework widget does exactly that \
                     with `hudframework.IHUDWidget`",
                    decl.name
                ),
                name.span,
            ));
        };
        if !interface.is_interface {
            return Err(Diagnostic::parse(
                format!("`{qualified}` is a class, not an interface"),
                name.span,
            ));
        }
        for member in &interface.members {
            let Member::Function(required) = member else {
                continue;
            };
            let found = decl.members.iter().find_map(|m| match m {
                Member::Function(f) if f.name == required.name => Some(f),
                _ => None,
            });
            let Some(found) = found else {
                return Err(Diagnostic::new(
                    Stage::Codegen,
                    format!(
                        "`{}` declares `implements {qualified}` but does not implement \
                         `{}({})`",
                        decl.name,
                        required.name,
                        required
                            .sig
                            .params
                            .iter()
                            .map(|p| p.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    decl.span,
                ));
            };
            if found.sig.params.len() != required.sig.params.len() {
                return Err(Diagnostic::new(
                    Stage::Codegen,
                    format!(
                        "`{}.{}` takes {} parameter(s) but `{qualified}` requires {}",
                        decl.name,
                        found.name,
                        found.sig.params.len(),
                        required.sig.params.len()
                    ),
                    found.span,
                ));
            }
            if !matches!(found.modifiers.visibility, None | Some(Visibility::Public)) {
                return Err(Diagnostic::new(
                    Stage::Codegen,
                    format!(
                        "`{}.{}` must be public to satisfy `{qualified}`",
                        decl.name, found.name
                    ),
                    found.span,
                ));
            }
        }
    }
    Ok(())
}

struct ClassPlan<'a> {
    decl: &'a ClassDecl,
    resolver: &'a Resolver,
    name: u32,
    /// Interned QName of the direct superclass, or 0 for an interface.
    super_name: u32,
    /// Interned QNames of every ancestor, `Object` first.
    chain: Vec<u32>,
    interfaces: Vec<u32>,
    flags: u8,
    /// Scope depth captured at `newclass`.
    captured: u32,
    /// Names of every member declared on this class, for resolving a bare
    /// identifier in a method body to `this.<name>`.
    members: HashSet<String>,
    member_names: HashMap<String, u32>,
    static_members: HashSet<String>,
    lookup_namespaces: Vec<u32>,
    protected_ns: Option<u32>,
}

pub fn compile_unit(unit: &CompilationUnit) -> Result<Vec<u8>> {
    compile_units(std::slice::from_ref(unit))
}

/// Compile several parsed source files into one ABC block.
///
/// A widget needs this: its document class lives in the unnamed package while its interface lives in
/// `hudframework`, and AS3 allows only one package per file. `WeaponCND.swf` is built the same way, with one
/// ABC holding both `hudframework.IHUDWidget` and `Main`.
pub fn compile_units(units: &[CompilationUnit]) -> Result<Vec<u8>> {
    compile_units_with_types(units, &HashMap::new())
}

pub fn compile_units_with_types(
    units: &[CompilationUnit],
    external_types: &HashMap<String, String>,
) -> Result<Vec<u8>> {
    let mut packages: Vec<&Package> = Vec::new();
    for unit in units {
        if unit.packages.len() != 1 {
            let span = unit.packages.get(1).map(|p| p.span).unwrap_or_default();
            return Err(Diagnostic::unsupported(
                "a source file must declare exactly one package",
                span,
            ));
        }
        packages.push(&unit.packages[0]);
    }
    if packages.iter().all(|p| p.classes.is_empty()) {
        let span = packages.first().map(|p| p.span).unwrap_or_default();
        return Err(Diagnostic::unsupported(
            "no classes are declared, so there is nothing to emit",
            span,
        ));
    }

    // Imports are per-file, so each package resolves names with its own table.
    let mut resolvers: Vec<Resolver> = packages
        .iter()
        .map(|p| Resolver::build(p))
        .collect::<Result<Vec<_>>>()?;

    let mut declared: HashMap<String, ClassDecl> = HashMap::new();
    for package in &packages {
        for class in &package.classes {
            declared.insert(qualify(package, &class.name), class.clone());
        }
    }

    for resolver in &mut resolvers {
        for name in declared.keys().chain(external_types.keys()) {
            let (pkg, simple) = split_qualified(name);
            if pkg == resolver.package {
                resolver.declared.insert(simple.to_string(), name.clone());
            }
        }
    }
    let mut ancestors = external_types.clone();
    for (index, package) in packages.iter().enumerate() {
        for class in &package.classes {
            let parent = match &class.extends {
                Some(name) => resolvers[index].resolve(name)?,
                None => "Object".into(),
            };
            ancestors.insert(qualify(package, &class.name), parent);
        }
    }
    for resolver in &mut resolvers {
        resolver.ancestors = ancestors.clone();
    }

    // Every class paired with the file it came from, so it keeps that file's
    // import table.
    let entries: Vec<(usize, &ClassDecl)> = packages
        .iter()
        .enumerate()
        .flat_map(|(i, p)| p.classes.iter().map(move |c| (i, c)))
        .collect();

    for &(file, decl) in &entries {
        check_implements(decl, &declared, &resolvers[file])?;
    }

    let ordered = definition_order(&entries, &packages, &resolvers)?;

    let mut pool = ConstantPool::new();
    let mut plans = Vec::new();
    for &(file, decl) in &ordered {
        plans.push(plan_class(
            &mut pool,
            &resolvers[file],
            &declared,
            packages[file],
            decl,
        )?);
    }

    let mut abc = AbcFile::new(pool);
    let mut class_bodies: Vec<ClassEmission> = Vec::new();
    for plan in &plans {
        class_bodies.push(emit_class(&mut abc, plan)?);
    }

    for (index, plan) in plans.iter().enumerate() {
        let e = &class_bodies[index];
        abc.instances.push(InstanceInfo {
            name: plan.name,
            super_name: plan.super_name,
            flags: plan.flags,
            protected_ns: plan.protected_ns,
            interfaces: plan.interfaces.clone(),
            iinit: e.iinit,
            traits: e.instance_traits.clone(),
        });
    }
    for e in &class_bodies {
        abc.classes.push(ClassInfo {
            cinit: e.cinit,
            traits: e.class_traits.clone(),
        });
    }

    let unit_span = packages[0].span;
    let script_init = abc.methods.len() as u32;
    abc.methods.push(MethodInfo::default());
    abc.scripts.push(ScriptInfo {
        init: script_init,
        traits: plans
            .iter()
            .enumerate()
            .map(|(index, plan)| Trait {
                attributes: 0,
                name: plan.name,
                kind: TraitKind::Class {
                    slot_id: index as u32 + 1,
                    class_index: index as u32,
                },
            })
            .collect(),
    });

    let script_code = script_init_code(&plans);
    let stats = script_code
        .analyze(SCRIPT_INIT_SCOPE_DEPTH, 1)
        .map_err(|e| Diagnostic::codegen(e, unit_span))?;
    abc.bodies.push(MethodBody {
        method: script_init,
        max_stack: stats.max_stack,
        local_count: stats.local_count,
        init_scope_depth: SCRIPT_INIT_SCOPE_DEPTH,
        max_scope_depth: stats.max_scope_depth,
        exceptions: script_code.exception_table(),
        code: script_code
            .assemble()
            .map_err(|e| Diagnostic::codegen(e, unit_span))?,
        traits: Vec::new(),
    });

    abc.write().map_err(|e| Diagnostic::codegen(e, unit_span))
}

fn plan_class<'a>(
    pool: &mut ConstantPool,
    resolver: &'a Resolver,
    declared: &HashMap<String, ClassDecl>,
    package: &Package,
    decl: &'a ClassDecl,
) -> Result<ClassPlan<'a>> {
    match decl.modifiers.visibility {
        None | Some(Visibility::Public) => {}
        Some(_) => {
            return Err(Diagnostic::unsupported(
                "only `public` (or unqualified) top-level types are emitted in this phase",
                decl.modifiers.span,
            ));
        }
    }

    let qualified = if package.name.is_empty() {
        decl.name.clone()
    } else {
        format!("{}.{}", package.name, decl.name)
    };

    let super_qualified = if decl.is_interface {
        None
    } else {
        Some(match &decl.extends {
            Some(name) => resolver.resolve(name)?,
            None => "Object".to_string(),
        })
    };

    // The superclass is interned before the class being declared: the runtime
    // needs it first (`getlex` the base, then `newclass`).
    let super_name = match &super_qualified {
        Some(s) => {
            let (pkg, simple) = split_qualified(s);
            pool.qname(NsKind::PackageNamespace, pkg, simple)
        }
        None => 0,
    };

    // An interface pushes no ancestor scopes at all: `WeaponCND.swf` builds its own `IHUDWidget` with a bare
    // `pushnull; newclass` at scope depth 2, while its `Main` pushes all seven of `MovieClip`'s ancestors to
    // reach depth 9.
    let chain = match &super_qualified {
        None => Vec::new(),
        Some(s) => ancestor_chain(s, declared, resolver, decl.span)?
            .iter()
            .map(|q| {
                let (pkg, simple) = split_qualified(q);
                pool.qname(NsKind::PackageNamespace, pkg, simple)
            })
            .collect(),
    };
    let captured = GLOBAL_SCOPE_DEPTH + chain.len() as u32;

    let mut interfaces = Vec::new();
    for name in &decl.implements {
        let q = resolver.resolve(name)?;
        let (pkg, simple) = split_qualified(&q);
        interfaces.push(pool.qname(NsKind::PackageNamespace, pkg, simple));
    }

    let name = pool.qname(NsKind::PackageNamespace, &package.name, &decl.name);

    // Interface methods live in a namespace of their own, spelled `package:Interface` with kind `Namespace`,
    // checked against `WeaponCND.swf`, whose `IHUDWidget.processMessage` trait sits in
    // `Namespace("hudframework:IHUDWidget")`. A class's own public members instead use the public namespace,
    // which is `PackageNamespace("")`.
    let member_ns = if decl.is_interface {
        let (pkg, simple) = split_qualified(&qualified);
        pool.namespace(NsKind::Namespace, &format!("{pkg}:{simple}"))
    } else {
        pool.namespace(NsKind::PackageNamespace, "")
    };

    let mut flags = if decl.is_interface {
        CLASS_SEALED | CLASS_INTERFACE
    } else if decl.modifiers.is_dynamic {
        0
    } else {
        // AS3 classes are sealed unless declared `dynamic`; `WeaponCND.swf`'s document class is sealed (flags 0x09).
        CLASS_SEALED
    };
    if decl.modifiers.is_final {
        flags |= CLASS_FINAL;
    }

    let mut members = HashSet::new();
    for member in &decl.members {
        match member {
            Member::Function(f) => members.insert(f.name.clone()),
            Member::Var(v) => members.insert(v.name.clone()),
        };
    }

    let mut member_names = HashMap::new();
    let mut static_members = HashSet::new();
    let mut lookup_namespaces = vec![member_ns];
    let mut protected_ns = None;
    for member in &decl.members {
        let (name, modifiers) = match member {
            Member::Function(f) => (&f.name, &f.modifiers),
            Member::Var(v) => (&v.name, &v.modifiers),
        };
        let ns = match modifiers.visibility {
            Some(Visibility::Private) => pool.namespace(NsKind::PrivateNs, &qualified),
            Some(Visibility::Protected) => {
                let ns = pool.namespace(NsKind::ProtectedNamespace, &qualified);
                protected_ns = Some(ns);
                ns
            }
            Some(Visibility::Internal) => pool.namespace(NsKind::PackageInternalNs, &package.name),
            _ => member_ns,
        };
        if !lookup_namespaces.contains(&ns) {
            lookup_namespaces.push(ns);
        }
        member_names.insert(name.clone(), pool.qname_in(ns, name));
        if modifiers.is_static {
            static_members.insert(name.clone());
        }
    }
    Ok(ClassPlan {
        decl,
        resolver,
        name,
        super_name,
        chain,
        interfaces,
        flags,
        captured,
        members,
        member_names,
        static_members,
        lookup_namespaces,
        protected_ns,
    })
}

struct ClassEmission {
    iinit: u32,
    cinit: u32,
    instance_traits: Vec<Trait>,
    class_traits: Vec<Trait>,
}

fn emit_class(abc: &mut AbcFile, plan: &ClassPlan<'_>) -> Result<ClassEmission> {
    let mut instance_traits = Vec::new();
    let mut class_traits = Vec::new();
    let mut constructor = None;
    for member in &plan.decl.members {
        let (name, modifiers, kind) = match member {
            Member::Var(v) => {
                let type_name = type_multiname(&mut abc.pool, plan, &v.type_ref)?;
                (
                    &v.name,
                    &v.modifiers,
                    if v.is_const {
                        TraitKind::Const {
                            slot_id: 0,
                            type_name,
                        }
                    } else {
                        TraitKind::Slot {
                            slot_id: 0,
                            type_name,
                            value_index: 0,
                            value_kind: 0,
                        }
                    },
                )
            }
            Member::Function(f) if !plan.decl.is_interface && f.name == plan.decl.name => {
                if f.sig.return_type != TypeRef::Any {
                    return Err(Diagnostic::parse(
                        "a constructor cannot declare a return type",
                        f.span,
                    ));
                }
                if constructor.replace(f).is_some() {
                    return Err(Diagnostic::parse("duplicate constructor", f.span));
                }
                continue;
            }
            Member::Function(f) => {
                let method = declare_method(abc, plan, f)?;
                if let Some(body) = &f.body {
                    if plan.decl.is_interface {
                        return Err(Diagnostic::parse("interface method has a body", f.span));
                    }
                    let code = compile_method_body(abc, plan, f, body, false)?;
                    push_body(abc, method, code, plan.captured + 1, f.span)?;
                } else if !plan.decl.is_interface {
                    return Err(Diagnostic::parse("method has no body", f.span));
                }
                let kind = match f.accessor {
                    Accessor::None => TraitKind::Method { disp_id: 0, method },
                    Accessor::Getter => TraitKind::Getter { disp_id: 0, method },
                    Accessor::Setter => TraitKind::Setter { disp_id: 0, method },
                };
                (&f.name, &f.modifiers, kind)
            }
        };
        let trait_ = Trait {
            name: plan.member_names[name],
            kind,
            attributes: (if modifiers.is_override { 0x20 } else { 0 })
                | (if modifiers.is_final { 0x10 } else { 0 }),
        };
        if modifiers.is_static {
            class_traits.push(trait_);
        } else {
            instance_traits.push(trait_);
        }
    }
    let empty = FunctionDecl {
        modifiers: Modifiers::default(),
        accessor: Accessor::None,
        name: plan.decl.name.clone(),
        sig: FunctionSig {
            params: Vec::new(),
            return_type: TypeRef::Any,
        },
        body: Some(Block {
            statements: Vec::new(),
            span: plan.decl.span,
        }),
        span: plan.decl.span,
    };
    let ctor = constructor.unwrap_or(&empty);
    let iinit = declare_method(abc, plan, ctor)?;
    if !plan.decl.is_interface {
        let body = ctor
            .body
            .as_ref()
            .ok_or_else(|| Diagnostic::parse("constructor has no body", ctor.span))?;
        let code = compile_method_body(abc, plan, ctor, body, true)?;
        push_body(abc, iinit, code, plan.captured + 1, ctor.span)?;
    }
    let mut initializer = empty.clone();
    initializer.modifiers.is_static = true;
    initializer.sig.return_type = TypeRef::Void;
    initializer.body.as_mut().unwrap().statements = field_initializers(plan, true);
    let cinit = if initializer.body.as_ref().unwrap().statements.is_empty() {
        emit_empty_initializer(abc, plan.captured, plan.decl.span)?
    } else {
        let index = declare_method(abc, plan, &initializer)?;
        let code = compile_method_body(
            abc,
            plan,
            &initializer,
            initializer.body.as_ref().unwrap(),
            false,
        )?;
        push_body(abc, index, code, plan.captured, plan.decl.span)?;
        index
    };
    Ok(ClassEmission {
        iinit,
        cinit,
        instance_traits,
        class_traits,
    })
}

fn field_initializers(plan: &ClassPlan<'_>, is_static: bool) -> Vec<Stmt> {
    plan.decl
        .members
        .iter()
        .filter_map(|m| {
            let Member::Var(v) = m else {
                return None;
            };
            if v.modifiers.is_static != is_static {
                return None;
            }
            v.init.as_ref().map(|value| Stmt::InitializeField {
                name: v.name.clone(),
                value: value.clone(),
            })
        })
        .collect()
}

fn declare_method(abc: &mut AbcFile, plan: &ClassPlan<'_>, f: &FunctionDecl) -> Result<u32> {
    let mut param_types = Vec::new();
    let mut flags = 0;
    let mut options = Vec::new();
    for p in &f.sig.params {
        if p.is_rest {
            flags |= METHOD_NEED_REST;
            continue;
        }
        if let Some(value) = &p.default {
            let constant = match value {
                Expr::Null(_) => (0, 0x0C),
                Expr::Bool(true, _) => (0, 0x0B),
                Expr::Bool(false, _) => (0, 0x0A),
                Expr::Int(v, _) => (abc.pool.int(*v as i32), 0x03),
                Expr::Number(v, _) => (abc.pool.double(*v), 0x06),
                Expr::Str(v, _) => (abc.pool.string(v), 0x01),
                _ => {
                    return Err(Diagnostic::unsupported(
                        "nonliteral parameter default",
                        p.span,
                    ));
                }
            };
            flags |= METHOD_HAS_OPTIONAL;
            options.push(constant);
        } else if !options.is_empty() {
            return Err(Diagnostic::parse(
                "required parameter follows optional parameter",
                p.span,
            ));
        }
        param_types.push(type_multiname(&mut abc.pool, plan, &p.type_ref)?);
    }
    let return_type = type_multiname(&mut abc.pool, plan, &f.sig.return_type)?;
    let index = abc.methods.len() as u32;
    // `method_info.name` is informational (the AVM does not use it) and the shipping reference file leaves it
    // empty too.
    abc.methods.push(MethodInfo {
        param_types,
        return_type,
        name: 0,
        flags,
        options,
    });
    Ok(index)
}

fn type_multiname(pool: &mut ConstantPool, plan: &ClassPlan<'_>, ty: &TypeRef) -> Result<u32> {
    Ok(match ty {
        TypeRef::Vector(item) => {
            let vector = pool.qname(NsKind::PackageNamespace, "__AS3__.vec", "Vector");
            let item = type_multiname(pool, plan, item)?;
            pool.type_name(vector, item)
        }
        TypeRef::Any => 0,
        TypeRef::Void => pool.qname(NsKind::PackageNamespace, "", "void"),
        TypeRef::Named(name) => {
            let qualified = plan.resolver_resolve(name)?;
            let (pkg, simple) = split_qualified(&qualified);
            pool.qname(NsKind::PackageNamespace, pkg, simple)
        }
    })
}

impl ClassPlan<'_> {
    /// Type names inside a class body resolve exactly as the class header's did.
    fn resolver_resolve(&self, name: &DottedName) -> Result<String> {
        self.resolver.resolve(name)
    }
}

fn emit_empty_initializer(abc: &mut AbcFile, captured: u32, span: Span) -> Result<u32> {
    let method = abc.methods.len() as u32;
    abc.methods.push(MethodInfo::default());
    let mut code = CodeBuilder::new();
    code.emit(Op::ReturnVoid);
    push_body(abc, method, code, captured, span)?;
    Ok(method)
}

fn push_body(
    abc: &mut AbcFile,
    method: u32,
    code: CodeBuilder,
    init_scope_depth: u32,
    span: Span,
) -> Result<()> {
    let signature = &abc.methods[method as usize];
    let min_locals =
        1 + signature.param_types.len() as u32 + u32::from(signature.flags & METHOD_NEED_REST != 0);
    let stats = code
        .analyze(init_scope_depth, min_locals)
        .map_err(|e| Diagnostic::codegen(e, span))?;
    // Above 64, Scaleform's AS3 register file allocates oversized pages and
    // later NULL-derefs while unlinking them from its free list.
    if stats.local_count > 64 {
        return Err(Diagnostic::codegen(
            format!(
                "this method needs {} local registers; Scaleform crashes above 64, so split it or declare fewer `var`s",
                stats.local_count
            ),
            span,
        ));
    }
    abc.bodies.push(MethodBody {
        method,
        max_stack: stats.max_stack,
        local_count: stats.local_count,
        init_scope_depth,
        max_scope_depth: stats.max_scope_depth,
        exceptions: code.exception_table(),
        code: code.assemble().map_err(|e| Diagnostic::codegen(e, span))?,
        traits: Vec::new(),
    });
    Ok(())
}

/// The one script initialiser: builds each class from its ancestor chain and publishes it on the global object.
fn script_init_code(plans: &[ClassPlan<'_>]) -> CodeBuilder {
    let mut code = CodeBuilder::new();
    code.emit(Op::GetLocal0).emit(Op::PushScope);
    for (index, plan) in plans.iter().enumerate() {
        code.emit(Op::GetScopeObject(0));
        // One scope per ancestor, `Object` first. `WeaponCND.swf` does the same
        // for `MovieClip`, which is what makes its classes capture depth 9.
        for &ancestor in &plan.chain {
            code.emit(Op::GetLex(ancestor)).emit(Op::PushScope);
        }
        // An interface has no base class value; `newclass` takes null.
        if plan.super_name == 0 {
            code.emit(Op::PushNull);
        } else {
            code.emit(Op::GetLex(plan.super_name));
        }
        code.emit(Op::NewClass(index as u32));
        for _ in 0..plan.chain.len() {
            code.emit(Op::PopScope);
        }
        code.emit(Op::InitProperty(plan.name));
    }
    code.emit(Op::ReturnVoid);
    code
}

struct BodyGen<'a> {
    pool: &'a mut ConstantPool,
    class: &'a ClassDecl,
    members: &'a HashSet<String>,
    static_members: &'a HashSet<String>,
    lookup_namespaces: &'a [u32],
    resolver: &'a Resolver,
    class_name: u32,
    static_context: bool,
    /// Public namespace: where an unqualified property reference is looked up.
    public_ns: u32,
    code: CodeBuilder,
    locals: HashMap<String, u32>,
    /// The declared type of the numeric locals, by register.
    numeric_locals: HashMap<u32, Numeric>,
    next_local: u32,
    /// Scratch registers handed back by `release`. Scaleform's register file
    /// mishandles methods with more than 64 locals, so temporaries are reused.
    free_temps: Vec<u32>,
    /// (break target, continue target) for each enclosing loop.
    loops: Vec<(crate::abc::code::Label, crate::abc::code::Label)>,
}

fn compile_method_body(
    abc: &mut AbcFile,
    plan: &ClassPlan<'_>,
    f: &FunctionDecl,
    body: &Block,
    is_constructor: bool,
) -> Result<CodeBuilder> {
    let public_ns = abc.pool.namespace(NsKind::PackageNamespace, "");
    let mut builder = BodyGen {
        pool: &mut abc.pool,
        class: plan.decl,
        members: &plan.members,
        static_members: &plan.static_members,
        lookup_namespaces: &plan.lookup_namespaces,
        resolver: plan.resolver,
        class_name: plan.name,
        static_context: f.modifiers.is_static,
        public_ns,
        code: CodeBuilder::new(),
        locals: HashMap::new(),
        numeric_locals: HashMap::new(),
        next_local: 1,
        free_temps: Vec::new(),
        loops: Vec::new(),
    };
    for p in &f.sig.params {
        let slot = builder.next_local;
        builder.next_local += 1;
        builder.declare_local(&p.name, slot, &p.type_ref);
    }

    // Every method body establishes `this` as its scope first; a constructor
    // then chains to the base class before anything may touch `this`.
    builder.code.emit(Op::GetLocal0).emit(Op::PushScope);

    let mut statements = &body.statements[..];
    if is_constructor {
        // An explicit leading `super(...)` is the constructor's own chain call;
        // otherwise AS3 inserts a zero-argument one.
        let explicit = statements.first().and_then(|s| match s {
            Stmt::Expr(Expr::Call { callee, args, .. }) if matches!(**callee, Expr::Super(_)) => {
                Some(args)
            }
            _ => None,
        });
        builder.code.emit(Op::GetLocal0);
        match explicit {
            Some(args) => {
                for a in args {
                    builder.expr_value(a)?;
                }
                builder.code.emit(Op::ConstructSuper(args.len() as u32));
                statements = &statements[1..];
            }
            None => {
                builder.code.emit(Op::ConstructSuper(0));
            }
        }
    }

    if is_constructor {
        for init in field_initializers(plan, false) {
            builder.statement(&init)?;
        }
    }
    for stmt in statements {
        builder.statement(stmt)?;
    }
    if !ends_in_return(statements) {
        builder.code.emit(Op::ReturnVoid);
    }
    Ok(builder.code)
}

fn ends_in_return(statements: &[Stmt]) -> bool {
    matches!(statements.last(), Some(Stmt::Return(_)))
}

impl BodyGen<'_> {
    fn temp(&mut self) -> u32 {
        self.free_temps.pop().unwrap_or_else(|| {
            let slot = self.next_local;
            self.next_local += 1;
            slot
        })
    }

    fn release(&mut self, slot: u32) {
        self.code.emit(Op::Kill(slot));
        self.free_temps.push(slot);
    }

    fn prop(&mut self, name: &str) -> u32 {
        if self.lookup_namespaces.len() == 1 {
            self.pool.qname_in(self.public_ns, name)
        } else {
            let set = self.pool.ns_set(self.lookup_namespaces);
            self.pool.multiname(name, set)
        }
    }

    fn indexed(&mut self) -> u32 {
        let set = self.pool.ns_set(&[self.public_ns]);
        self.pool.multiname_l(set)
    }

    fn statement(&mut self, stmt: &Stmt) -> Result<()> {
        match stmt {
            Stmt::InitializeField { name, value } => {
                self.code.emit(Op::GetLocal0);
                self.expr_value(value)?;
                let property = self.prop(name);
                self.code.emit(Op::InitProperty(property));
                Ok(())
            }
            Stmt::Throw(value) => {
                self.expr_value(value)?;
                self.code.emit(Op::Throw);
                Ok(())
            }
            Stmt::Try { body, catches } => {
                let from = self.code.new_label();
                let to = self.code.new_label();
                let end = self.code.new_label();
                self.code.place(from).emit(Op::Nop);
                self.statement(&Stmt::Block(body.clone()))?;
                self.code.place(to).emit(Op::Jump(end));
                for (name, ty, body) in catches {
                    let handler = self.code.new_label();
                    let ty = self.type_index(ty)?;
                    self.code.catch(from, to, handler, ty);
                    self.code
                        .place(handler)
                        .emit(Op::GetLocal0)
                        .emit(Op::PushScope);
                    let slot = self.next_local;
                    self.next_local += 1;
                    let previous = self.locals.insert(name.clone(), slot);
                    self.code.emit(Op::SetLocal(slot));
                    self.statement(&Stmt::Block(body.clone()))?;
                    if let Some(old) = previous {
                        self.locals.insert(name.clone(), old);
                    } else {
                        self.locals.remove(name);
                    }
                    self.code.emit(Op::Jump(end));
                }
                self.code.place(end);
                Ok(())
            }
            Stmt::Empty => Ok(()),
            Stmt::Block(b) => {
                for s in &b.statements {
                    self.statement(s)?;
                }
                Ok(())
            }
            Stmt::Expr(e) => self.expr_discard(e),
            Stmt::Var(v) => {
                if self.locals.contains_key(&v.name) {
                    return Err(Diagnostic::parse(
                        format!("`{}` is declared twice in the same method", v.name),
                        v.span,
                    ));
                }
                let slot = self.next_local;
                self.next_local += 1;
                let is_number = declared_numeric(&v.type_ref) == Some(Numeric::Number);
                match &v.init {
                    Some(init) if is_number => self.number_value(init)?,
                    Some(init) => {
                        self.expr_value(init)?;
                    }
                    // Scaleform rejects a method where null and a number reach the same register.
                    None if is_number => {
                        let nan = self.pool.double(f64::NAN);
                        self.code.emit(Op::PushDouble(nan));
                    }
                    // An uninitialised typed local still has to hold something
                    // the verifier accepts before it is read.
                    None => {
                        self.code.emit(Op::PushNull);
                    }
                }
                self.declare_local(&v.name, slot, &v.type_ref);
                self.code.emit(Op::SetLocal(slot));
                Ok(())
            }
            Stmt::Return(None) => {
                self.code.emit(Op::ReturnVoid);
                Ok(())
            }
            Stmt::Return(Some(e)) => {
                self.expr_value(e)?;
                // AVM2 coerces a returned value to the method's declared return
                // type, so no explicit coercion is emitted here.
                self.code.emit(Op::ReturnValue);
                Ok(())
            }
            Stmt::If {
                cond,
                then,
                otherwise,
            } => {
                let else_label = self.code.new_label();
                self.expr_value(cond)?;
                self.code.emit(Op::IfFalse(else_label));
                self.statement(then)?;
                match otherwise {
                    None => {
                        self.code.place(else_label);
                    }
                    Some(alt) => {
                        let end = self.code.new_label();
                        self.code.emit(Op::Jump(end));
                        self.code.place(else_label);
                        self.statement(alt)?;
                        self.code.place(end);
                    }
                }
                Ok(())
            }
            Stmt::While { cond, body } => {
                let top = self.code.new_label();
                let end = self.code.new_label();
                self.code.place(top).emit(Op::Label);
                self.expr_value(cond)?;
                self.code.emit(Op::IfFalse(end));
                self.loops.push((end, top));
                self.statement(body)?;
                self.loops.pop();
                self.code.emit(Op::Jump(top));
                self.code.place(end);
                Ok(())
            }
            Stmt::For {
                init,
                cond,
                update,
                body,
            } => {
                self.statement(init)?;
                let top = self.code.new_label();
                let next = self.code.new_label();
                let end = self.code.new_label();
                self.code.place(top).emit(Op::Label);
                if let Some(cond) = cond {
                    self.expr_value(cond)?;
                    self.code.emit(Op::IfFalse(end));
                }
                self.loops.push((end, next));
                self.statement(body)?;
                self.loops.pop();
                self.code.place(next);
                if let Some(update) = update {
                    self.expr_discard(update)?;
                }
                self.code.emit(Op::Jump(top));
                self.code.place(end);
                Ok(())
            }
            Stmt::ForIn {
                variable,
                iterable,
                each,
                body,
            } => {
                self.statement(&Stmt::Var(variable.clone()))?;
                let object = self.temp();
                let index = self.temp();
                self.expr_value(iterable)?;
                self.code.emit(Op::SetLocal(object));
                self.code.emit(Op::PushByte(0)).emit(Op::SetLocal(index));
                let top = self.code.new_label();
                let end = self.code.new_label();
                self.code
                    .place(top)
                    .emit(Op::Label)
                    .emit(Op::HasNext2(object, index))
                    .emit(Op::IfFalse(end));
                self.code
                    .emit(Op::GetLocal(object))
                    .emit(Op::GetLocal(index));
                self.code
                    .emit(if *each { Op::NextValue } else { Op::NextName });
                let slot = self.locals[&variable.name];
                if self.is_number_local(slot) {
                    self.code.emit(Op::ConvertD);
                }
                self.code.emit(Op::SetLocal(slot));
                self.loops.push((end, top));
                self.statement(body)?;
                self.loops.pop();
                self.code.emit(Op::Jump(top));
                self.code.place(end);
                self.release(index);
                self.release(object);
                Ok(())
            }
            Stmt::Break(None) => match self.loops.last() {
                Some(&(brk, _)) => {
                    self.code.emit(Op::Jump(brk));
                    Ok(())
                }
                None => Err(Diagnostic::parse("`break` outside a loop", Span::default())),
            },
            Stmt::Continue(None) => match self.loops.last() {
                Some(&(_, cont)) => {
                    self.code.emit(Op::Jump(cont));
                    Ok(())
                }
                None => Err(Diagnostic::parse(
                    "`continue` outside a loop",
                    Span::default(),
                )),
            },
            Stmt::Break(Some(_)) | Stmt::Continue(Some(_)) => Err(Diagnostic::unsupported(
                "labelled `break`/`continue` is not lowered in this phase",
                Span::default(),
            )),
            Stmt::Unsupported { what, span } => Err(Diagnostic::unsupported(
                format!("`{what}` statements are not lowered in this phase"),
                *span,
            )),
        }
    }

    /// Compile an expression used as a statement: nothing may be left behind.
    fn expr_discard(&mut self, e: &Expr) -> Result<()> {
        match e {
            Expr::Postfix {
                target,
                increment,
                span,
            } => {
                self.assign_value(
                    target,
                    Some(if *increment { BinOp::Add } else { BinOp::Sub }),
                    &Expr::Int(1, *span),
                    *span,
                )?;
                self.code.emit(Op::Pop);
                Ok(())
            }
            Expr::Call { callee, args, span } => {
                let name = self.call_target(callee, *span)?;
                for a in args {
                    self.expr_value(a)?;
                }
                self.code.emit(Op::CallPropVoid {
                    name,
                    arg_count: args.len() as u32,
                });
                Ok(())
            }
            Expr::Assign {
                target,
                op,
                value,
                span,
            } => {
                self.assign_value(target, *op, value, *span)?;
                self.code.emit(Op::Pop);
                Ok(())
            }
            other => {
                self.expr_value(other)?;
                self.code.emit(Op::Pop);
                Ok(())
            }
        }
    }

    /// Push the receiver of a call and return the multiname to invoke on it.
    fn call_target(&mut self, callee: &Expr, span: Span) -> Result<u32> {
        if let Some(name) = qualified_expr(callee) {
            if name.contains('.')
                && (self.resolver.ancestors.contains_key(&name) || builtin_super(&name).is_some())
            {
                let (pkg, simple) = split_qualified(&name);
                let mn = self.pool.qname(NsKind::PackageNamespace, pkg, simple);
                self.code.emit(Op::FindPropStrict(mn));
                return Ok(mn);
            }
        }
        match callee {
            Expr::Member { object, name, .. } => {
                self.expr_value(object)?;
                Ok(self.prop(name))
            }
            Expr::Ident(name, _) => {
                let mn = self.lexical(name);
                if self.locals.contains_key(name) {
                    return Err(Diagnostic::unsupported(
                        format!("calling the local variable `{name}` as a function is not lowered"),
                        span,
                    ));
                }
                if self.members.contains(name) {
                    self.receiver(name);
                } else {
                    // Not a member of this class: leave the lookup to the scope
                    // chain, which is what an unqualified call means.
                    self.code.emit(Op::FindPropStrict(mn));
                }
                Ok(mn)
            }
            Expr::Super(_) => Err(Diagnostic::unsupported(
                "`super.method()` needs callsuper, which this phase does not emit",
                span,
            )),
            _ => Err(Diagnostic::unsupported(
                "only `object.method(...)` and `name(...)` calls are lowered in this phase",
                span,
            )),
        }
    }

    fn assign_value(
        &mut self,
        target: &Expr,
        op: Option<BinOp>,
        value: &Expr,
        span: Span,
    ) -> Result<()> {
        let local = match target {
            Expr::Ident(name, _) => self.locals.get(name).copied(),
            _ => None,
        };
        let is_number_local = local.is_some_and(|slot| self.is_number_local(slot));
        let mut receiver = None;
        let mut index = None;
        let mut property = None;
        if local.is_none() {
            match target {
                Expr::Ident(name, _) => {
                    let mn = self.prop(name);
                    property = Some(mn);
                    if self.members.contains(name) {
                        self.receiver(name);
                    } else {
                        self.code.emit(Op::FindPropStrict(mn));
                    }
                }
                Expr::Member { object, name, .. } => {
                    self.expr_value(object)?;
                    property = Some(self.prop(name));
                }
                Expr::Index {
                    object, index: key, ..
                } => {
                    self.expr_value(object)?;
                    let obj = self.temp();
                    self.code.emit(Op::SetLocal(obj));
                    receiver = Some(obj);
                    self.expr_value(key)?;
                    let key_slot = self.temp();
                    self.code.emit(Op::SetLocal(key_slot));
                    index = Some(key_slot);
                    property = Some(self.indexed());
                }
                _ => return Err(Diagnostic::parse("invalid assignment target", span)),
            }
            if receiver.is_none() {
                let obj = self.temp();
                self.code.emit(Op::SetLocal(obj));
                receiver = Some(obj);
            }
        }
        if let Some(operator) = op {
            if let Some(slot) = local {
                self.code.emit(Op::GetLocal(slot));
            } else {
                self.code.emit(Op::GetLocal(receiver.unwrap()));
                if let Some(index) = index {
                    self.code
                        .emit(Op::GetLocal(index))
                        .emit(Op::GetPropertyIndexed(property.unwrap()));
                } else {
                    self.code.emit(Op::GetProperty(property.unwrap()));
                }
            }
            self.expr_value(value)?;
            self.code.emit(match operator {
                BinOp::Add => Op::Add,
                BinOp::Sub => Op::Subtract,
                BinOp::Mul => Op::Multiply,
                BinOp::Div => Op::Divide,
                BinOp::Mod => Op::Modulo,
                BinOp::BitAnd => Op::BitAnd,
                BinOp::BitOr => Op::BitOr,
                BinOp::BitXor => Op::BitXor,
                BinOp::Shl => Op::LShift,
                BinOp::Shr => Op::RShift,
                BinOp::UShr => Op::URShift,
                _ => {
                    return Err(Diagnostic::unsupported(
                        "unsupported compound assignment",
                        span,
                    ));
                }
            });
            let result = binary_numeric(operator, Some(Numeric::Number), self.numeric(value));
            if is_number_local && result != Some(Numeric::Number) {
                self.code.emit(Op::ConvertD);
            }
        } else if is_number_local {
            self.number_value(value)?;
        } else {
            self.expr_value(value)?;
        }
        if let Some(slot) = local {
            self.code.emit(Op::Dup).emit(Op::SetLocal(slot));
        } else {
            let result = self.temp();
            self.code
                .emit(Op::SetLocal(result))
                .emit(Op::GetLocal(receiver.unwrap()));
            if let Some(index) = index {
                self.code.emit(Op::GetLocal(index));
            }
            self.code.emit(Op::GetLocal(result));
            self.code.emit(if index.is_some() {
                Op::SetPropertyIndexed(property.unwrap())
            } else {
                Op::SetProperty(property.unwrap())
            });
            self.code.emit(Op::GetLocal(result));
            self.release(result);
            if let Some(index) = index {
                self.release(index);
            }
            self.release(receiver.unwrap());
        }
        Ok(())
    }

    fn type_index(&mut self, ty: &TypeRef) -> Result<u32> {
        match ty {
            TypeRef::Any => Ok(0),
            TypeRef::Void => Ok(self.pool.qname(NsKind::PackageNamespace, "", "void")),
            TypeRef::Named(name) => {
                let qualified = self.resolver.resolve(name)?;
                let (pkg, name) = split_qualified(&qualified);
                Ok(self.pool.qname(NsKind::PackageNamespace, pkg, name))
            }
            TypeRef::Vector(item) => {
                let base = self
                    .pool
                    .qname(NsKind::PackageNamespace, "__AS3__.vec", "Vector");
                let item = self.type_index(item)?;
                Ok(self.pool.type_name(base, item))
            }
        }
    }

    fn receiver(&mut self, name: &str) {
        self.code.emit(
            if self.static_members.contains(name) && !self.static_context {
                Op::GetLex(self.class_name)
            } else {
                Op::GetLocal0
            },
        );
    }

    fn lexical(&mut self, name: &str) -> u32 {
        if name == "Vector" {
            return self
                .pool
                .qname(NsKind::PackageNamespace, "__AS3__.vec", "Vector");
        }
        if let Some(pkg) = self.resolver.imports.get(name) {
            return self.pool.qname(NsKind::PackageNamespace, pkg, name);
        }
        if let Some(qualified) = self.resolver.declared.get(name) {
            let (pkg, name) = split_qualified(qualified);
            return self.pool.qname(NsKind::PackageNamespace, pkg, name);
        }
        self.prop(name)
    }

    fn expr_value(&mut self, e: &Expr) -> Result<()> {
        if let Some(name) = qualified_expr(e) {
            if name.contains('.')
                && (self.resolver.ancestors.contains_key(&name) || builtin_super(&name).is_some())
            {
                let (pkg, simple) = split_qualified(&name);
                let mn = self.pool.qname(NsKind::PackageNamespace, pkg, simple);
                self.code.emit(Op::GetLex(mn));
                return Ok(());
            }
        }
        match e {
            Expr::Postfix { span, .. } => {
                return Err(Diagnostic::unsupported(
                    "postfix value expressions are not supported; separate the increment from its value",
                    *span,
                ));
            }
            Expr::Null(_) => {
                self.code.emit(Op::PushNull);
            }
            Expr::Bool(true, _) => {
                self.code.emit(Op::PushTrue);
            }
            Expr::Bool(false, _) => {
                self.code.emit(Op::PushFalse);
            }
            Expr::Int(v, _) => {
                // A byte-sized literal has a one-operand form and needs no pool
                // entry at all.
                if let Ok(b) = i8::try_from(*v) {
                    self.code.emit(Op::PushByte(b));
                } else if let Ok(i) = i32::try_from(*v) {
                    let idx = self.pool.int(i);
                    self.code.emit(Op::PushInt(idx));
                } else {
                    let idx = self.pool.double(*v as f64);
                    self.code.emit(Op::PushDouble(idx));
                }
            }
            Expr::Number(v, _) => {
                let idx = self.pool.double(*v);
                self.code.emit(Op::PushDouble(idx));
            }
            Expr::Str(s, _) => {
                let idx = self.pool.string(s);
                self.code.emit(Op::PushString(idx));
            }
            Expr::This(_) => {
                self.code.emit(Op::GetLocal0);
            }
            Expr::Ident(name, span) => {
                if let Some(&slot) = self.locals.get(name) {
                    self.code.emit(match slot {
                        1 => Op::GetLocal1,
                        2 => Op::GetLocal2,
                        3 => Op::GetLocal3,
                        n => Op::GetLocal(n),
                    });
                } else if self.members.contains(name) {
                    let mn = self.prop(name);
                    self.receiver(name);
                    self.code.emit(Op::GetProperty(mn));
                } else {
                    let mn = self.lexical(name);
                    // Unqualified and not ours: `getlex` is exactly
                    // findpropstrict+getproperty, which is how a class or
                    // package-level name resolves.
                    let _ = span;
                    self.code.emit(Op::GetLex(mn));
                }
            }
            Expr::Member { object, name, .. } => {
                let mn = self.prop(name);
                self.expr_value(object)?;
                self.code.emit(Op::GetProperty(mn));
            }
            Expr::Call { callee, args, span } => {
                let name = self.call_target(callee, *span)?;
                for a in args {
                    self.expr_value(a)?;
                }
                self.code.emit(Op::CallProperty {
                    name,
                    arg_count: args.len() as u32,
                });
            }
            Expr::Unary { op, operand, span } => {
                self.expr_value(operand)?;
                match op {
                    UnOp::Not => {
                        self.code.emit(Op::Not);
                    }
                    UnOp::Neg => {
                        self.code.emit(Op::Negate);
                    }
                    UnOp::Plus => {}
                    UnOp::BitNot => {
                        self.code.emit(Op::BitNot);
                    }
                    UnOp::TypeOf => {
                        self.code.emit(Op::TypeOf);
                    }
                    other => {
                        return Err(Diagnostic::unsupported(
                            format!("unary `{other:?}` is not lowered in this phase"),
                            *span,
                        ));
                    }
                }
            }
            Expr::Binary { op, lhs, rhs, span } => self.binary(*op, lhs, rhs, *span)?,
            Expr::Assign {
                target,
                op,
                value,
                span,
            } => self.assign_value(target, *op, value, *span)?,
            Expr::Super(span) => {
                return Err(Diagnostic::unsupported(
                    "`super` is only lowered as a constructor's first statement in this phase",
                    *span,
                ));
            }
            Expr::New { callee, args, .. } => {
                self.expr_value(callee)?;
                for arg in args {
                    self.expr_value(arg)?;
                }
                self.code.emit(Op::Construct(args.len() as u32));
            }
            Expr::Index { object, index, .. } => {
                let mn = self.indexed();
                self.expr_value(object)?;
                self.expr_value(index)?;
                self.code.emit(Op::GetPropertyIndexed(mn));
            }
            Expr::ArrayLit { items, .. } => {
                for item in items {
                    self.expr_value(item)?;
                }
                self.code.emit(Op::NewArray(items.len() as u32));
            }
            Expr::ObjectLit { entries, .. } => {
                for (key, value) in entries {
                    let key = self.pool.string(key);
                    self.code.emit(Op::PushString(key));
                    self.expr_value(value)?;
                }
                self.code.emit(Op::NewObject(entries.len() as u32));
            }
            Expr::TypeApply {
                base, item_type, ..
            } => {
                self.expr_value(base)?;
                let item = self.type_index(item_type)?;
                self.code.emit(Op::GetLex(item)).emit(Op::ApplyType(1));
            }
            Expr::VectorLit {
                item_type, items, ..
            } => {
                let vector = self
                    .pool
                    .qname(NsKind::PackageNamespace, "__AS3__.vec", "Vector");
                let item = self.type_index(item_type)?;
                self.code
                    .emit(Op::GetLex(vector))
                    .emit(Op::GetLex(item))
                    .emit(Op::ApplyType(1));
                let cast = self.temp();
                self.code
                    .emit(Op::SetLocal(cast))
                    .emit(Op::GetLocal(cast))
                    .emit(Op::PushNull);
                self.release(cast);
                for item in items {
                    self.expr_value(item)?;
                }
                self.code
                    .emit(Op::NewArray(items.len() as u32))
                    .emit(Op::Call(1));
            }
            Expr::Conditional {
                cond,
                then,
                otherwise,
                ..
            } => {
                let kind = self.meeting(then, otherwise);
                self.conditional(cond, then, otherwise, kind)?;
            }
        }
        Ok(())
    }

    fn conditional(
        &mut self,
        cond: &Expr,
        then: &Expr,
        otherwise: &Expr,
        kind: Option<Numeric>,
    ) -> Result<()> {
        let alternate = self.code.new_label();
        let end = self.code.new_label();
        self.expr_value(cond)?;
        self.code.emit(Op::IfFalse(alternate));
        self.value_as(then, kind)?;
        self.code.emit(Op::Jump(end));
        self.code.place(alternate);
        self.value_as(otherwise, kind)?;
        self.code.place(end);
        Ok(())
    }

    fn declare_local(&mut self, name: &str, slot: u32, ty: &TypeRef) {
        self.locals.insert(name.to_string(), slot);
        if let Some(kind) = declared_numeric(ty) {
            self.numeric_locals.insert(slot, kind);
        }
    }

    fn is_number_local(&self, slot: u32) -> bool {
        self.numeric_locals.get(&slot) == Some(&Numeric::Number)
    }

    /// Emit `e` for a place that other paths reach with a value of `kind`. Scaleform types the place Number when
    /// an integer and a Number meet there, but converts neither, so arithmetic then reads the integer's bits as
    /// a double. A conversion after that point is skipped: the value already counts as a Number.
    fn value_as(&mut self, e: &Expr, kind: Option<Numeric>) -> Result<()> {
        match (kind, negative_literal(e)) {
            (Some(Numeric::Number), _) => self.number_value(e),
            (Some(Numeric::Integer), Some(v)) => self.expr_value(&Expr::Int(v, e.span())),
            _ => self.expr_value(e),
        }
    }

    fn number_value(&mut self, e: &Expr) -> Result<()> {
        match e {
            Expr::Int(v, span) => self.expr_value(&Expr::Number(*v as f64, *span)),
            Expr::Conditional {
                cond,
                then,
                otherwise,
                ..
            } => self.conditional(cond, then, otherwise, Some(Numeric::Number)),
            _ => {
                self.expr_value(e)?;
                if self.numeric(e) != Some(Numeric::Number) && negative_literal(e).is_none() {
                    self.code.emit(Op::ConvertD);
                }
                Ok(())
            }
        }
    }

    /// The kind both values need where they meet, or `None` when either may be something else than a number.
    fn meeting(&self, a: &Expr, b: &Expr) -> Option<Numeric> {
        let kind = |e: &Expr| match e {
            Expr::Member { name, .. } if DISPLAY_NUMBERS.contains(&name.as_str()) => {
                Some(Numeric::Number)
            }
            _ => self.numeric(e),
        };
        merged_numeric(kind(a), kind(b))
    }

    fn numeric(&self, e: &Expr) -> Option<Numeric> {
        match e {
            Expr::Int(v, _) if i32::try_from(*v).is_ok() => Some(Numeric::Integer),
            Expr::Int(..) | Expr::Number(..) => Some(Numeric::Number),
            Expr::Ident(name, _) => match self.locals.get(name) {
                Some(slot) => self.numeric_locals.get(slot).copied(),
                None if name == "NaN" => Some(Numeric::Number),
                None => self.member_numeric(name, false),
            },
            Expr::Member { object, name, .. } => match &**object {
                Expr::This(_) => self.member_numeric(name, false),
                Expr::Ident(class, _) if class == "Math" || class == "Number" => {
                    Some(Numeric::Number)
                }
                _ => None,
            },
            Expr::Call { callee, .. } => match &**callee {
                Expr::Ident(name, _) if name == "Number" => Some(Numeric::Number),
                Expr::Ident(name, _) if name == "int" || name == "uint" => Some(Numeric::Integer),
                Expr::Ident(name, _) => self.member_numeric(name, true),
                Expr::Member { object, name, .. } => match &**object {
                    Expr::This(_) => self.member_numeric(name, true),
                    Expr::Ident(class, _) if class == "Math" => Some(Numeric::Number),
                    _ => None,
                },
                _ => None,
            },
            Expr::Unary { op, operand, .. } => match op {
                UnOp::Neg if negative_literal(e).is_some() => Some(Numeric::Integer),
                UnOp::Neg => Some(Numeric::Number),
                UnOp::Plus => self.numeric(operand),
                UnOp::BitNot => Some(Numeric::Integer),
                _ => None,
            },
            Expr::Binary {
                op: BinOp::And | BinOp::Or,
                lhs,
                rhs,
                ..
            } => self.meeting(lhs, rhs),
            Expr::Binary { op, lhs, rhs, .. } => {
                binary_numeric(*op, self.numeric(lhs), self.numeric(rhs))
            }
            Expr::Conditional {
                then, otherwise, ..
            } => self.meeting(then, otherwise),
            _ => None,
        }
    }

    fn member_numeric(&self, name: &str, called: bool) -> Option<Numeric> {
        self.class.members.iter().find_map(|member| match member {
            Member::Var(v) if v.name == name && !called => declared_numeric(&v.type_ref),
            Member::Function(f) if f.name == name => match (f.accessor, called) {
                (Accessor::Getter, false) | (Accessor::None, true) => {
                    declared_numeric(&f.sig.return_type)
                }
                _ => None,
            },
            _ => None,
        })
    }

    fn binary(&mut self, op: BinOp, lhs: &Expr, rhs: &Expr, span: Span) -> Result<()> {
        // `&&` and `||` must not evaluate their right operand unconditionally,
        // so they branch rather than reducing to an opcode.
        if matches!(op, BinOp::And | BinOp::Or) {
            let end = self.code.new_label();
            let kind = self.meeting(lhs, rhs);
            self.value_as(lhs, kind)?;
            self.code.emit(Op::Dup);
            self.code.emit(if op == BinOp::And {
                Op::IfFalse(end)
            } else {
                Op::IfTrue(end)
            });
            self.code.emit(Op::Pop);
            self.value_as(rhs, kind)?;
            self.code.place(end);
            return Ok(());
        }

        self.expr_value(lhs)?;
        self.expr_value(rhs)?;
        let simple = match op {
            BinOp::Add => Some(Op::Add),
            BinOp::Sub => Some(Op::Subtract),
            BinOp::Mul => Some(Op::Multiply),
            BinOp::Div => Some(Op::Divide),
            BinOp::Mod => Some(Op::Modulo),
            BinOp::BitAnd => Some(Op::BitAnd),
            BinOp::BitOr => Some(Op::BitOr),
            BinOp::BitXor => Some(Op::BitXor),
            BinOp::Shl => Some(Op::LShift),
            BinOp::Shr => Some(Op::RShift),
            BinOp::UShr => Some(Op::URShift),
            BinOp::Is => Some(Op::IsTypeLate),
            BinOp::As => Some(Op::AsTypeLate),
            BinOp::InstanceOf => Some(Op::InstanceOf),
            BinOp::In => Some(Op::In),
            BinOp::Eq => Some(Op::Equals),
            BinOp::StrictEq => Some(Op::StrictEquals),
            BinOp::Lt => Some(Op::LessThan),
            BinOp::Le => Some(Op::LessEquals),
            BinOp::Gt => Some(Op::GreaterThan),
            BinOp::Ge => Some(Op::GreaterEquals),
            _ => None,
        };
        if let Some(o) = simple {
            self.code.emit(o);
            return Ok(());
        }
        match op {
            // AVM2 has no `notEquals`; negating the equality is what a compiler
            // emits when the result is a value rather than a branch.
            BinOp::Ne => {
                self.code.emit(Op::Equals).emit(Op::Not);
                Ok(())
            }
            BinOp::StrictNe => {
                self.code.emit(Op::StrictEquals).emit(Op::Not);
                Ok(())
            }
            other => Err(Diagnostic::unsupported(
                format!("the `{other:?}` operator is not lowered in this phase"),
                span,
            )),
        }
    }
}

/// The value of `-1` and the like. The source means an integer, but `negate` leaves a Number.
fn negative_literal(e: &Expr) -> Option<i64> {
    match e {
        Expr::Unary {
            op: UnOp::Neg,
            operand,
            ..
        } => match **operand {
            Expr::Int(v, _) => i32::try_from(v).ok().map(|_| -v),
            _ => None,
        },
        _ => None,
    }
}

fn qualified_expr(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Ident(name, _) => Some(name.clone()),
        Expr::Member { object, name, .. } => Some(format!("{}.{name}", qualified_expr(object)?)),
        _ => None,
    }
}
