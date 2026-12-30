//! Derives a `PexFilePayload` from a type-checked Papyrus AST.
//!
//! PapyrusCompiler is not byte-deterministic: the user-flag names in the string table and the function order within
//! a state follow per-process randomized .NET `Hashtable` order. This codegen is deterministic, so parity is checked
//! by order-canonicalized semantic equivalence (see the golden tests), never raw bytes.

use crate::ast::*;
use crate::parser::ParsedGroup;
use crate::pex::{
    PEX_MAGIC, PexDebugFunctionPayload, PexDebugInfoPayload, PexDebugPropertyGroupPayload,
    PexDebugStructOrderPayload, PexFilePayload, PexFunctionPayload, PexInstructionPayload,
    PexLocalPayload, PexObjectPayload, PexParamPayload, PexPropertyPayload, PexStatePayload,
    PexStructMemberPayload, PexStructPayload, PexUserFlagPayload, PexValuePayload,
    PexVariablePayload,
};
use crate::profile::GameProfile;
use crate::source_resolver::SourceResolver;
use crate::typeck::{NodeId, PapyrusType, TypeckResult, binary_result_type};
use std::collections::{HashMap, HashSet};

const OP_IADD: u8 = 0x01;
const OP_FADD: u8 = 0x02;
const OP_ISUB: u8 = 0x03;
const OP_FSUB: u8 = 0x04;
const OP_IMUL: u8 = 0x05;
const OP_FMUL: u8 = 0x06;
const OP_IDIV: u8 = 0x07;
const OP_FDIV: u8 = 0x08;
const OP_IMOD: u8 = 0x09;
const OP_NOT: u8 = 0x0A;
const OP_INEG: u8 = 0x0B;
const OP_FNEG: u8 = 0x0C;
const OP_ASSIGN: u8 = 0x0D;
const OP_CAST: u8 = 0x0E;
const OP_CMP_EQ: u8 = 0x0F;
const OP_CMP_LT: u8 = 0x10;
const OP_CMP_LE: u8 = 0x11;
const OP_CMP_GT: u8 = 0x12;
const OP_CMP_GE: u8 = 0x13;
const OP_JMP: u8 = 0x14;
const OP_JMPT: u8 = 0x15;
const OP_JMPF: u8 = 0x16;
const OP_CALLMETHOD: u8 = 0x17;
const OP_CALLPARENT: u8 = 0x18;
const OP_CALLSTATIC: u8 = 0x19;
const OP_RETURN: u8 = 0x1A;
const OP_STRCAT: u8 = 0x1B;
const OP_IS: u8 = 0x24;
const OP_LOCKGUARDS: u8 = 0x30;
const OP_UNLOCKGUARDS: u8 = 0x31;
const OP_TRYLOCKGUARDS: u8 = 0x32;
/// Placeholder dest of a deferred argument cast in `build_call`, back-patched with the real `::tempN`.
const CAST_PLACEHOLDER: &str = "::__cast_ph__";
const OP_PROPGET: u8 = 0x1C;
const OP_PROPSET: u8 = 0x1D;
const OP_ARRAYCREATE: u8 = 0x1E;
const OP_ARRAYLENGTH: u8 = 0x1F;
const OP_ARRAYGETELEMENT: u8 = 0x20;
const OP_ARRAYSETELEMENT: u8 = 0x21;
const OP_STRUCTCREATE: u8 = 0x25;
const OP_STRUCTGET: u8 = 0x26;
const OP_STRUCTSET: u8 = 0x27;
const OP_ARRAYFINDELEMENT: u8 = 0x22;
const OP_ARRAYRFINDELEMENT: u8 = 0x23;
const OP_ARRAYFINDSTRUCT: u8 = 0x28;
const OP_ARRAYRFINDSTRUCT: u8 = 0x29;
const OP_ARRAYGETALLMATCHINGSTRUCTS: u8 = 0x2F;
const OP_ARRAYADD: u8 = 0x2A;
const OP_ARRAYINSERT: u8 = 0x2B;
const OP_ARRAYREMOVELAST: u8 = 0x2C;
const OP_ARRAYREMOVE: u8 = 0x2D;
const OP_ARRAYCLEAR: u8 = 0x2E;

const VT_NONE: u8 = 0;
const VT_IDENT: u8 = 1;
const VT_STRING: u8 = 2;
const VT_INT: u8 = 3;
const VT_FLOAT: u8 = 4;
const VT_BOOL: u8 = 5;

pub fn compile(
    ast: &ScriptNode,
    tc: &TypeckResult,
    resolver: &SourceResolver,
    profile: GameProfile,
    _flags: Option<&str>,
    script_docstring: &str,
    property_groups: &[ParsedGroup],
    source_script_name: Option<&str>,
) -> PexFilePayload {
    Codegen::new(
        ast,
        tc,
        resolver,
        profile,
        script_docstring,
        property_groups,
        source_script_name,
    )
    .run()
}

struct Codegen<'a> {
    ast: &'a ScriptNode,
    tc: &'a TypeckResult,
    resolver: &'a SourceResolver,
    profile: GameProfile,
    /// Expr address -> NodeId, from the same walk typeck uses.
    expr_ids: HashMap<usize, NodeId>,
    /// `::tempN` counter: script-global and never reset, so a second function continues the numbering.
    temp_counter: u32,
    /// Per-type FIFO free-list of reusable temps keyed by lowercased type (PCompiler `pUnusedTempVarsByType`).
    /// Cleared per function, shared across nested blocks.
    unused_temps: HashMap<String, Vec<String>>,
    /// Lowercased auto-property name -> backing variable `::<Name>_var`. In-script reads and writes of an auto
    /// property hit it directly, never PROPGET/PROPSET.
    prop_vars: HashMap<String, String>,
    /// Lowercased name -> declared casing of every property with no backing variable (full Get/Set and
    /// `AutoReadOnly`). Bare-name reads go through PROPGET on `self`; the bare name would reference a variable that
    /// does not exist.
    handler_props: HashMap<String, String>,
    /// Whether the shared `::nonevar` sentinel for discarded void results is allocated in this function.
    nonevar_used: bool,
    /// Script-level names (variables and properties) -> type, for `NameExpr`s typeck leaves unresolved (property
    /// handler bodies).
    members: HashMap<String, PapyrusType>,
    scope: HashMap<String, PapyrusType>,
    // Per-function scratch, reset in `lower_function`.
    instrs: Vec<PexInstructionPayload>,
    debug_lines: Vec<u16>,
    /// Block-scope stack for locals ordering: a block's own temps first, then its declared locals and nested blocks
    /// in source order (PCompiler's per-block prepend). Flattened depth-first into the `.localTable` at function exit.
    block_stack: Vec<BlockFrame>,
    /// Label id -> index of the next instruction emitted after the label is placed.
    labels: HashMap<u32, usize>,
    /// (jump instruction index, target label), back-patched to relative offsets after the body is laid out.
    pending_jumps: Vec<(usize, u32)>,
    label_counter: u32,
    /// Guard lists of the enclosing `LockGuard`/`TryLockGuard` bodies, outermost first;
    /// a `Return` unlocks them innermost first.
    held_guards: Vec<Vec<String>>,
    /// Object docstring, threaded from the parser because `ScriptNode` has no docstring field.
    script_docstring: &'a str,
    /// Shadow-mangling suffix counter (PapyrusGen.MangleFunctionVariables `iCurMangleSuffix`): script-global, never
    /// reset.
    mangle_counter: u32,
    /// Lowercased local names already declared in the current function; a later re-declaration is shadow-mangled.
    declared_locals: HashSet<String>,
    planned_locals: HashMap<usize, String>,
    /// Lowercased name -> emitted name for shadowed locals, scoped to the declaring block.
    local_aliases: HashMap<String, String>,
    /// Lowercased local/param name -> declared casing. References emit it, not the reference-site casing.
    local_names: HashMap<String, String>,
    /// Script-global lowercased identifier -> first-seen casing. Stock interns one casing per identifier (`Debug.Trace`
    /// then `debug.trace` both emit the first).
    ident_casing: HashMap<String, String>,
    /// `Group` declarations in source order for the FO4 debug property-group table, threaded from the parser.
    property_groups: &'a [ParsedGroup],
    source_script_name: Option<&'a str>,
}

impl<'a> Codegen<'a> {
    fn new(
        ast: &'a ScriptNode,
        tc: &'a TypeckResult,
        resolver: &'a SourceResolver,
        profile: GameProfile,
        script_docstring: &'a str,
        property_groups: &'a [ParsedGroup],
        source_script_name: Option<&'a str>,
    ) -> Self {
        let mut expr_ids = HashMap::new();
        crate::compiler::walk_preorder(ast, |id, node| {
            if let crate::compiler::WalkNode::Expr(e) = node {
                expr_ids.insert(e as *const Expr as usize, id);
            }
        });
        let mut prop_vars = HashMap::new();
        let mut handler_props = HashMap::new();
        let mut members = HashMap::new();
        for p in &ast.properties {
            members.insert(p.name.to_lowercase(), parse_ty(&p.ty));
            if p.flags.iter().any(|f| f.eq_ignore_ascii_case("Auto")) {
                prop_vars.insert(p.name.to_lowercase(), format!("::{}_var", p.name));
            } else {
                handler_props.insert(p.name.to_lowercase(), p.name.clone());
            }
        }
        // Inherited properties dispatch through PROPGET/PROPSET on self, except `Auto` ones under
        // `inherited_auto_property_vars` (Starfield), which use the ancestor's backing variable. Own properties inserted
        // above win.
        if let Some(parent) = &ast.parent {
            for ancestor in resolver.get_hierarchy(parent) {
                if let Some(anc) = resolver.parsed(&ancestor) {
                    for p in &anc.properties {
                        // Record the inherited type so reads don't spuriously cast.
                        members
                            .entry(p.name.to_lowercase())
                            .or_insert_with(|| parse_ty(&resolver.qualify_type(&anc, &p.ty)));
                        if profile.inherited_auto_property_vars && has_flag(&p.flags, "Auto") {
                            prop_vars
                                .entry(p.name.to_lowercase())
                                .or_insert_with(|| format!("::{}_var", p.name));
                        } else if !prop_vars.contains_key(&p.name.to_lowercase()) {
                            handler_props
                                .entry(p.name.to_lowercase())
                                .or_insert_with(|| p.name.clone());
                        }
                    }
                }
            }
        }
        for v in &ast.variables {
            members.insert(v.name.to_lowercase(), parse_ty(&v.ty));
        }
        Self {
            ast,
            tc,
            resolver,
            profile,
            expr_ids,
            temp_counter: 0,
            unused_temps: HashMap::new(),
            prop_vars,
            handler_props,
            nonevar_used: false,
            members,
            scope: HashMap::new(),
            instrs: Vec::new(),
            debug_lines: Vec::new(),
            block_stack: Vec::new(),
            labels: HashMap::new(),
            pending_jumps: Vec::new(),
            label_counter: 0,
            held_guards: Vec::new(),
            script_docstring,
            property_groups,
            source_script_name,
            mangle_counter: 0,
            declared_locals: HashSet::new(),
            planned_locals: HashMap::new(),
            local_aliases: HashMap::new(),
            local_names: HashMap::new(),
            ident_casing: HashMap::new(),
        }
    }

    fn emitted_script_name(&self) -> String {
        self.source_script_name
            .unwrap_or(&self.ast.name)
            .to_string()
    }

    /// Returns `name` in its first-seen casing, locking that casing on first use.
    fn intern_ident(&mut self, name: &str) -> String {
        self.ident_casing
            .entry(name.to_lowercase())
            .or_insert_with(|| name.to_string())
            .clone()
    }

    fn run(mut self) -> PexFilePayload {
        let parent = self.parent_name();

        // Iterate the original AST nodes, not a clone: expression addresses must match the NodeId map.
        let ast = self.ast;
        let mut debug_functions = Vec::new();

        // The script-global ::tempN counter advances in source order across every callable, whatever state owns it. Lower
        // callables in line order, then route each payload back to its state. The exe lowercases a non-auto state's name
        // but keeps the auto state's source casing (which also lands in the object's auto_state header field).
        let mut auto_state = String::new();
        let mut state_names: Vec<String> = vec![String::new()];
        let mut work: Vec<(String, FnOrEvent)> = source_ordered(&ast.functions, &ast.events)
            .into_iter()
            .map(|it| (String::new(), it))
            .collect();
        for st in &ast.states {
            let sname = if st.is_auto {
                st.name.clone()
            } else {
                st.name.to_lowercase()
            };
            if st.is_auto {
                auto_state = sname.clone();
            }
            if !state_names.contains(&sname) {
                state_names.push(sname.clone());
            }
            for it in source_ordered(&st.functions, &st.events) {
                work.push((sname.clone(), it));
            }
        }
        // Full-property Get/Set bodies take their temps in source order too.
        for p in &ast.properties {
            for (kind, accessor) in [(1u8, &p.getter), (2, &p.setter)] {
                if let Some(f) = accessor {
                    work.push((String::new(), FnOrEvent::Accessor(f, p, kind)));
                }
            }
        }
        work.sort_by_key(|(_, it)| it.line());
        // Member-variable names are interned first (stock writes the variable table before function bodies), so their
        // declared casing wins.
        for v in &ast.variables {
            self.intern_ident(&v.name);
        }
        let mut state_funcs: HashMap<String, Vec<PexFunctionPayload>> = HashMap::new();
        let mut accessors: HashMap<(String, u8), PexFunctionPayload> = HashMap::new();
        for (sname, it) in &work {
            let (payload, dbg) = match it {
                FnOrEvent::Fn(f) => self.func_from_def(f, &f.name, &f.name, sname, 0),
                FnOrEvent::Event(e) => self.lower_event(e, sname),
                FnOrEvent::Accessor(f, p, kind) => {
                    let prefix = if *kind == 1 { "get" } else { "set" };
                    self.func_from_def(f, &format!("{prefix}_{}", p.name), &p.name, "", *kind)
                }
            };
            match it {
                FnOrEvent::Accessor(_, p, kind) => {
                    accessors.insert((p.name.to_lowercase(), *kind), payload);
                }
                _ => state_funcs.entry(sname.clone()).or_default().push(payload),
            }
            debug_functions.push(dbg);
        }
        let mut debug_functions = stock_state_debug_entries(debug_functions, &work, &state_names);
        let states: Vec<PexStatePayload> = state_names
            .into_iter()
            .map(|name| {
                let functions = state_funcs.remove(&name).unwrap_or_default();
                PexStatePayload { name, functions }
            })
            .collect();

        let (properties, variables) = self.build_props_and_vars(&mut debug_functions, &mut accessors);

        let structs: Vec<PexStructPayload> =
            self.ast
                .structs
                .iter()
                .map(|s| PexStructPayload {
                    name: s.name.clone(),
                    members: s
                        .members
                        .iter()
                        .map(|m| PexStructMemberPayload {
                            name: m.name.clone(),
                            ty: type_string_for_decl(&m.ty),
                            user_flags: self.user_flags_mask(&m.flags),
                            data: m.value.as_ref().and_then(const_value).unwrap_or(
                                PexValuePayload {
                                    value_type: VT_NONE,
                                    data: serde_json::Value::Null,
                                },
                            ),
                            is_const: has_flag(&m.flags, "Const"),
                            docstring: m.docstring.clone(),
                        })
                        .collect(),
                })
                .collect();

        let object_name = self.emitted_script_name();
        let mut object = PexObjectPayload {
            name: object_name.clone(),
            parent,
            docstring: self.script_docstring.to_string(),
            is_const: has_flag(&self.ast.flags, "Const"),
            auto_state,
            structs,
            user_flags: self.user_flags_mask(&self.ast.flags),
            variables,
            guards: self.ast.guards.clone(),
            properties,
            states,
        };
        let struct_types: HashMap<String, String> = self
            .resolver
            .struct_types(self.ast)
            .iter()
            .map(|(name, qualified)| (name.clone(), qualified.to_ascii_lowercase()))
            .collect();
        apply_type_name_case(&mut object, &struct_types, self.resolver);

        // FO4 debug property groups: each `Group` is a named entry; properties outside any group share the empty-name
        // group. Groups are emitted in the order of their first member property.
        let mut prop_to_group: HashMap<String, &ParsedGroup> = HashMap::new();
        for g in self.property_groups {
            for n in &g.prop_names {
                prop_to_group.insert(n.to_lowercase(), g);
            }
        }
        let mut order: Vec<String> = Vec::new();
        let mut members: HashMap<String, Vec<String>> = HashMap::new();
        for p in &object.properties {
            let gname = prop_to_group
                .get(&p.name.to_lowercase())
                .map(|g| g.name.clone())
                .unwrap_or_default();
            if !members.contains_key(&gname) {
                order.push(gname.clone());
            }
            members.entry(gname).or_default().push(p.name.clone());
        }
        // PapyrusCompiler 2.8 (FO4) and 4.7 (Starfield) both list the ungrouped properties' group last.
        if let Some(i) = order.iter().position(String::is_empty) {
            let ungrouped = order.remove(i);
            order.push(ungrouped);
        }
        let property_groups: Vec<PexDebugPropertyGroupPayload> = order
            .into_iter()
            .map(|gname| {
                let meta = self.property_groups.iter().find(|g| g.name == gname);
                PexDebugPropertyGroupPayload {
                    object_name: object.name.clone(),
                    group_name: gname.clone(),
                    docstring: meta.map(|g| g.docstring.clone()).unwrap_or_default(),
                    user_flags: meta.map(|g| self.user_flags_mask(&g.flags)).unwrap_or(0),
                    property_names: members.remove(&gname).unwrap_or_default(),
                }
            })
            .collect();

        // Source-order member names per struct; the member list in the table permutes via Hashtable.
        let struct_orders: Vec<PexDebugStructOrderPayload> = self
            .ast
            .structs
            .iter()
            .map(|s| PexDebugStructOrderPayload {
                object_name: object_name.clone(),
                struct_name: s.name.clone(),
                member_names: s.members.iter().map(|m| m.name.clone()).collect(),
            })
            .collect();

        // An empty object has no debug block.
        let debug_info =
            if debug_functions.is_empty() && property_groups.is_empty() && struct_orders.is_empty()
            {
                None
            } else {
                Some(PexDebugInfoPayload {
                    modification_time: 0, // neutralized; compile_source also zeroes it
                    functions: debug_functions,
                    property_groups,
                    struct_orders,
                })
            };

        let user_flags = default_user_flags(self.profile);
        let string_table = self.build_string_table(&user_flags, &object, debug_info.as_ref());

        PexFilePayload {
            magic: PEX_MAGIC,
            major_version: self.profile.major_version,
            minor_version: self.profile.minor_version,
            game_id: self.profile.game_id,
            compilation_time: 0,
            source_filename: format!("{}.psc", self.ast.name),
            username: String::new(),
            machine_name: String::new(),
            string_table,
            debug_info,
            user_flags,
            objects: vec![object],
        }
    }

    /// FO4 scripts with no explicit `extends` implicitly extend `ScriptObject`.
    fn parent_name(&self) -> String {
        match self.ast.parent.as_deref() {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => "ScriptObject".to_string(),
        }
    }

    /// User-flag bitmask for every user-flag-table name in `flags` (a flag's table index is its bit).
    fn user_flags_mask(&self, flags: &[String]) -> u32 {
        default_user_flags(self.profile)
            .iter()
            .filter(|uf| {
                flags.iter().any(|f| {
                    f.eq_ignore_ascii_case(&uf.name)
                        // The .flg composite `Collapsed = CollapsedOnRef & CollapsedOnBase`.
                        || (f.eq_ignore_ascii_case("collapsed") && uf.name.starts_with("collapsedon"))
                })
            })
            .fold(0u32, |bits, uf| bits | (1u32 << uf.index))
    }

    /// Only `Conditional` propagates to a property's backing variable; the other user flags stay on the property.
    fn var_user_flags(&self, flags: &[String]) -> u32 {
        if !has_flag(flags, "Conditional") {
            return 0;
        }
        self.conditional_bit()
    }

    fn conditional_bit(&self) -> u32 {
        default_user_flags(self.profile)
            .iter()
            .find(|uf| uf.name == "conditional")
            .map(|uf| 1u32 << uf.index)
            .unwrap_or(0)
    }

    /// All of a property's user flags except Conditional, which the exe places on the backing variable.
    fn prop_user_flags(&self, flags: &[String]) -> u32 {
        self.user_flags_mask(flags) & !self.conditional_bit()
    }

    /// Member variables, then properties. Auto properties emit a property (flags read|write|autovar = 7) plus a
    /// backing variable `::<Name>_var`. Handler properties take read|write flags from getter/setter presence, with
    /// bodies lowered to `get_<P>`/`set_<P>` (debug type 1/2, named after the property).
    fn build_props_and_vars(
        &mut self,
        debug_functions: &mut Vec<PexDebugFunctionPayload>,
        accessors: &mut HashMap<(String, u8), PexFunctionPayload>,
    ) -> (Vec<PexPropertyPayload>, Vec<PexVariablePayload>) {
        let ast = self.ast;
        let mut properties = Vec::new();
        let mut variables = Vec::new();
        for v in &ast.variables {
            variables.push(PexVariablePayload {
                name: v.name.clone(),
                ty: type_string_for_decl(&v.ty),
                user_flags: self.var_user_flags(&v.flags),
                data: v
                    .value
                    .as_ref()
                    .and_then(const_value)
                    .unwrap_or(PexValuePayload {
                        value_type: VT_NONE,
                        data: serde_json::Value::Null,
                    }),
                is_const: has_flag(&v.flags, "Const"),
            });
        }
        for p in &ast.properties {
            let is_auto = p.flags.iter().any(|f| f.eq_ignore_ascii_case("Auto"));
            let is_auto_read_only = p
                .flags
                .iter()
                .any(|f| f.eq_ignore_ascii_case("AutoReadOnly"));
            let ty = type_string_for_decl(&p.ty);
            if is_auto_read_only {
                // AutoReadOnly has no backing variable: the exe emits a read-only property with a synthesized getter returning
                // the constant. flags=0 with no getter makes the VM reject the whole class at load.
                let value = p
                    .default
                    .as_ref()
                    .and_then(const_value)
                    .unwrap_or(PexValuePayload {
                        value_type: VT_NONE,
                        data: serde_json::Value::Null,
                    });
                let line = p.pos.line as u16;
                properties.push(PexPropertyPayload {
                    name: p.name.clone(),
                    ty: ty.clone(),
                    docstring: p.docstring.clone(),
                    user_flags: self.prop_user_flags(&p.flags),
                    flags: 1,
                    auto_var: String::new(),
                    getter: Some(PexFunctionPayload {
                        name: format!("get_{}", p.name),
                        return_type: ty,
                        docstring: String::new(),
                        user_flags: 0,
                        is_native: false,
                        is_global: false,
                        params: Vec::new(),
                        locals: Vec::new(),
                        instructions: vec![PexInstructionPayload {
                            opcode: OP_RETURN,
                            args: vec![value],
                        }],
                    }),
                    setter: None,
                });
                debug_functions.push(self.dbg_fn(&p.name, "", 1, vec![line]));
                continue;
            }
            if is_auto {
                let var_name = format!("::{}_var", p.name);
                properties.push(PexPropertyPayload {
                    name: p.name.clone(),
                    ty: ty.clone(),
                    docstring: p.docstring.clone(),
                    user_flags: self.prop_user_flags(&p.flags),
                    flags: 7,
                    auto_var: var_name.clone(),
                    getter: None,
                    setter: None,
                });
                // The backing variable takes the property's const-ness, its default value and the Conditional flag (the exe puts
                // Conditional on the variable, not the property record).
                variables.push(PexVariablePayload {
                    name: var_name,
                    ty,
                    user_flags: self.var_user_flags(&p.flags),
                    data: p
                        .default
                        .as_ref()
                        .and_then(const_value)
                        .unwrap_or(PexValuePayload {
                            value_type: VT_NONE,
                            data: serde_json::Value::Null,
                        }),
                    is_const: has_flag(&p.flags, "Const"),
                });
                continue;
            }
            let mut flags = 0u8;
            let getter = accessors.remove(&(p.name.to_lowercase(), 1));
            let setter = accessors.remove(&(p.name.to_lowercase(), 2));
            flags |= u8::from(getter.is_some()) | (u8::from(setter.is_some()) << 1);
            properties.push(PexPropertyPayload {
                name: p.name.clone(),
                ty,
                docstring: p.docstring.clone(),
                user_flags: self.prop_user_flags(&p.flags),
                flags,
                auto_var: String::new(),
                getter,
                setter,
            });
        }
        (properties, variables)
    }

    /// Lowers a body into (locals, instructions, debug line numbers), resetting the per-function scratch first.
    fn lower_body_to_parts(
        &mut self,
        body: &[Stmt],
        return_type: &str,
        params: &[Parameter],
    ) -> (Vec<PexLocalPayload>, Vec<PexInstructionPayload>, Vec<u16>) {
        self.instrs.clear();
        self.debug_lines.clear();
        self.block_stack.clear();
        self.labels.clear();
        self.pending_jumps.clear();
        self.nonevar_used = false;
        self.scope.clear();
        // The temp free-list is per-function; the ::tempN counter runs script-global.
        self.unused_temps.clear();
        // The already-defined set is per-function; the mangle suffix counter is script-global.
        self.declared_locals.clear();
        self.local_aliases.clear();
        self.local_names.clear();
        for p in params {
            self.scope.insert(p.name.to_lowercase(), parse_ty(&p.ty));
            self.local_names
                .insert(p.name.to_lowercase(), p.name.to_string());
        }

        self.planned_locals.clear();
        self.plan_local_names(body);
        self.block_stack.push(BlockFrame::default());
        for stmt in body {
            self.lower_stmt(stmt, return_type);
        }
        self.resolve_jumps();
        let locals = self.block_stack.pop().unwrap().flatten();
        (
            locals,
            std::mem::take(&mut self.instrs),
            std::mem::take(&mut self.debug_lines),
        )
    }

    fn dbg_fn(&self, name: &str, state: &str, ty: u8, lines: Vec<u16>) -> PexDebugFunctionPayload {
        PexDebugFunctionPayload {
            object_name: self.emitted_script_name(),
            state_name: state.to_string(),
            function_name: name.to_string(),
            function_type: ty,
            line_numbers: lines,
        }
    }

    fn params_of(f: &FunctionDef) -> Vec<PexParamPayload> {
        f.params
            .iter()
            .map(|p| PexParamPayload {
                name: p.name.clone(),
                ty: type_string_for_decl(&p.ty),
            })
            .collect()
    }

    /// Also lowers property accessors and named-state functions. `emit_name` is the `.pex` function name (e.g.
    /// `get_P`); `dbg_name`/`dbg_type` drive the debug entry (property handlers use the property name, type 1/2).
    fn func_from_def(
        &mut self,
        f: &FunctionDef,
        emit_name: &str,
        dbg_name: &str,
        dbg_state: &str,
        dbg_type: u8,
    ) -> (PexFunctionPayload, PexDebugFunctionPayload) {
        let (locals, instructions, lines) =
            self.lower_body_to_parts(&f.body, &f.return_type, &f.params);
        let payload = PexFunctionPayload {
            name: emit_name.to_string(),
            return_type: type_string_for_decl(&f.return_type),
            docstring: f.docstring.clone(),
            user_flags: 0,
            is_native: f.is_native,
            is_global: f.is_global,
            params: Self::params_of(f),
            locals,
            instructions,
        };
        let dbg = self.dbg_fn(dbg_name, dbg_state, dbg_type, lines);
        (payload, dbg)
    }

    /// Events lower like void, non-global functions (debug type 0).
    fn lower_event(
        &mut self,
        e: &EventDef,
        dbg_state: &str,
    ) -> (PexFunctionPayload, PexDebugFunctionPayload) {
        let (locals, instructions, lines) = self.lower_body_to_parts(&e.body, "None", &e.params);
        let fn_name = remote_event_name(&e.name);
        let payload = PexFunctionPayload {
            name: fn_name.clone(),
            return_type: "None".to_string(),
            docstring: e.docstring.clone(),
            user_flags: 0,
            is_native: e.is_native,
            is_global: false,
            params: e
                .params
                .iter()
                .map(|p| PexParamPayload {
                    name: p.name.clone(),
                    ty: type_string_for_decl(&p.ty),
                })
                .collect(),
            locals,
            instructions,
        };
        let dbg = self.dbg_fn(&fn_name, dbg_state, 0, lines);
        (payload, dbg)
    }

    fn lower_stmt(&mut self, stmt: &Stmt, ret_type: &str) {
        match stmt {
            Stmt::ReturnStmt { value, pos } => {
                let line = pos.line as u16;
                let operand = match value {
                    Some(expr) => {
                        let v = self.lower_expr(expr, line);
                        self.cast_to(v, self.type_of_expr(expr), &parse_ty(ret_type), line)
                    }
                    None => PexValuePayload {
                        value_type: VT_NONE,
                        data: serde_json::Value::Null,
                    },
                };
                for guards in self.held_guards.clone().iter().rev() {
                    self.emit(OP_UNLOCKGUARDS, guard_operands(guards), line);
                }
                self.emit(OP_RETURN, vec![operand], line);
                self.mark_all_temps_unused();
            }
            Stmt::LocalVarStmt {
                name,
                ty,
                value,
                pos,
            } => {
                let line = pos.line as u16;
                self.scope.insert(name.to_lowercase(), parse_ty(ty));
                let emit_name = self.declare_local(stmt, name);
                self.block_stack
                    .last_mut()
                    .unwrap()
                    .entries
                    .push(LocalEntry::Decl(PexLocalPayload {
                        name: emit_name.clone(),
                        ty: type_string_for_decl(ty),
                    }));
                if let Some(expr) = value {
                    let target_ty = parse_ty(ty);
                    let v = self.lower_expr_for_target(expr, line, &target_ty);
                    self.emit(OP_ASSIGN, vec![ident(&emit_name), v], line);
                } else {
                    let lty = parse_ty(ty);
                    if let Some(default) = default_local_value(&lty) {
                        self.emit(OP_ASSIGN, vec![ident(&emit_name), default], line);
                    } else if matches!(
                        lty,
                        PapyrusType::Object(_) | PapyrusType::Array(_) | PapyrusType::Struct(_)
                    ) {
                        let none = PexValuePayload {
                            value_type: VT_NONE,
                            data: serde_json::Value::Null,
                        };
                        let v = self.cast_to(none, PapyrusType::None, &lty, line);
                        self.emit(OP_ASSIGN, vec![ident(&emit_name), v], line);
                    }
                }
            }
            Stmt::ExprStmt { expr, pos } => {
                let _ = self.lower_expr(expr, pos.line as u16);
                self.mark_all_temps_unused();
            }
            Stmt::AssignStmt {
                target,
                op,
                value,
                pos,
            } => {
                let line = pos.line as u16;
                if op != "=" {
                    self.lower_compound_assignment(target, op, value, line);
                    self.mark_all_temps_unused();
                    return;
                }
                match target {
                    Expr::NameExpr { name, .. } => {
                        let target_ty = self.type_of_expr(target);
                        // A property with no backing variable is written through PROPSET on `self`.
                        if let Some(member) = self.self_handler_prop(name) {
                            let dest = self.alloc_temp(&target_ty);
                            let raw = self.lower_expr(value, line);
                            let v = self.cast_to(raw, self.type_of_expr(value), &target_ty, line);
                            self.emit(OP_ASSIGN, vec![ident(&dest), v], line);
                            self.emit(
                                OP_PROPSET,
                                vec![ident(&member), ident("self"), ident(&dest)],
                                line,
                            );
                        } else {
                            let v = self.lower_expr_for_target(value, line, &target_ty);
                            self.emit(OP_ASSIGN, vec![ident(&self.resolve_name(name)), v], line);
                        }
                    }
                    Expr::ArrayAccessExpr { .. } | Expr::DotExpr { .. } => {
                        self.lower_element_assignment(target, None, value, line)
                    }
                    _ => {}
                }
                self.mark_all_temps_unused();
            }
            Stmt::IfStmt {
                condition,
                body,
                elseif_clauses,
                else_body,
                ..
            } => {
                let end = self.new_label();
                self.lower_branch(condition, body, end, ret_type);
                for c in elseif_clauses {
                    self.lower_branch(&c.condition, &c.body, end, ret_type);
                }
                self.enter_block();
                for s in else_body {
                    self.lower_stmt(s, ret_type);
                }
                self.exit_block();
                self.place_label(end);
                self.mark_all_temps_unused();
            }
            Stmt::WhileStmt {
                condition, body, ..
            } => {
                let start = self.new_label();
                let end = self.new_label();
                self.place_label(start);
                let line = condition.pos().line as u16;
                let cond = self.lower_expr(condition, line);
                self.emit_jump(OP_JMPF, Some(cond), end, line);
                self.enter_block();
                for s in body {
                    self.lower_stmt(s, ret_type);
                }
                self.exit_block();
                self.emit_jump(OP_JMP, None, start, self.last_line());
                self.place_label(end);
                self.mark_all_temps_unused();
            }
            Stmt::GuardStmt {
                try_lock,
                guards,
                body,
                else_body,
                pos,
            } => self.lower_guard_stmt(*try_lock, guards, body, else_body, *pos, ret_type),
        }
    }

    /// `LockGuard` unlocks on the `EndLockGuard` line. `TryLockGuard` lowers like `If TryLock(...)` whose then-branch
    /// unlocks before its closing jump; `Else` runs unlocked.
    fn lower_guard_stmt(&mut self, try_lock: bool, guards: &[String], body: &[Stmt], else_body: &[Stmt], pos: Pos, ret_type: &str) {
        let line = pos.line as u16;
        let (end, else_label) = (self.new_label(), self.new_label());
        // Stock mints the TryLock result temp after the whole statement, so back-patch a placeholder.
        let try_at = self.instrs.len();
        if try_lock {
            let mut args = vec![ident(CAST_PLACEHOLDER)];
            args.extend(guard_operands(guards));
            self.emit(OP_TRYLOCKGUARDS, args, line);
            self.emit_jump(OP_JMPF, Some(ident(CAST_PLACEHOLDER)), else_label, line);
        } else {
            self.emit(OP_LOCKGUARDS, guard_operands(guards), line);
        }
        self.held_guards.push(guards.to_vec());
        self.enter_block();
        for s in body {
            self.lower_stmt(s, ret_type);
        }
        self.exit_block();
        self.held_guards.pop();
        if !try_lock {
            self.emit(OP_UNLOCKGUARDS, guard_operands(guards), pos.end_line as u16);
            self.mark_all_temps_unused();
            return;
        }
        let last = self.last_line();
        self.emit(OP_UNLOCKGUARDS, guard_operands(guards), last);
        self.emit_jump(OP_JMP, None, end, last);
        self.place_label(else_label);
        self.enter_block();
        for s in else_body {
            self.lower_stmt(s, ret_type);
        }
        self.exit_block();
        let locked = self.alloc_temp(&PapyrusType::Bool);
        self.instrs[try_at].args[0] = ident(&locked);
        self.instrs[try_at + 1].args[0] = ident(&locked);
        self.place_label(end);
        self.mark_all_temps_unused();
    }

    /// `target op= value` lowers as `target = target op value`. Stock numbers the target's operand temps first, then
    /// the dest, but emits the value first and the target's operands after it, always materializing the value into
    /// the dest via ASSIGN. The operand code is buffered for that unless it produced jumps or labels.
    fn lower_element_assignment(&mut self, target: &Expr, compound_op: Option<&str>, value: &Expr, line: u16) {
        let target_ty = self.type_of_expr(target);
        let jumps_before = self.pending_jumps.len();
        let labels_before = self.labels.len();
        let instr_start = self.instrs.len();
        let (base, index) = match target {
            Expr::ArrayAccessExpr { array, index, .. } => {
                let arr = self.lower_expr(array, line);
                (arr, Some(self.lower_expr(index, line)))
            }
            Expr::DotExpr { object, .. } => (self.lower_expr(object, line), None),
            _ => return,
        };
        let buffered = (self.pending_jumps.len() == jumps_before && self.labels.len() == labels_before).then(|| {
            let i: Vec<_> = self.instrs.drain(instr_start..).collect();
            let l: Vec<_> = self.debug_lines.drain(instr_start..).collect();
            (i, l)
        });
        let dest = self.alloc_temp(&target_ty);
        let v = match compound_op {
            None => {
                let raw = self.lower_expr(value, line);
                self.cast_to(raw, self.type_of_expr(value), &target_ty, line)
            }
            Some(op) => {
                let current = self.lower_expr(target, line);
                self.lower_compound_value(current, &target_ty, op, value, line)
            }
        };
        self.emit(OP_ASSIGN, vec![ident(&dest), v], line);
        if let Some((i, l)) = buffered {
            self.instrs.extend(i);
            self.debug_lines.extend(l);
        }
        match (target, index) {
            (_, Some(idx)) => self.emit(OP_ARRAYSETELEMENT, vec![base, idx, ident(&dest)], line),
            (Expr::DotExpr { object, member, .. }, None) => {
                if self.struct_member_ty(&self.type_of_expr(object).to_string(), member).is_some() {
                    self.emit(OP_STRUCTSET, vec![base, ident(member), ident(&dest)], line);
                } else {
                    self.emit(OP_PROPSET, vec![ident(member), base, ident(&dest)], line);
                }
            }
            _ => {}
        }
    }

    fn lower_compound_assignment(&mut self, target: &Expr, op: &str, value: &Expr, line: u16) {
        let Some(arithmetic_op) = op.strip_suffix('=').filter(|op| !op.is_empty()) else {
            return;
        };
        match target {
            Expr::NameExpr { name, .. } => {
                let target_ty = self.type_of_expr(target);
                if let Some(member) = self.self_handler_prop(name) {
                    // Stock numbers the PROPSET dest temp before the operands and materializes the result into it via ASSIGN.
                    let dest = self.alloc_temp(&target_ty);
                    let current = self.alloc_temp(&target_ty);
                    self.emit(
                        OP_PROPGET,
                        vec![ident(&member), ident("self"), ident(&current)],
                        line,
                    );
                    let result = self.lower_compound_value(
                        ident(&current),
                        &target_ty,
                        arithmetic_op,
                        value,
                        line,
                    );
                    self.emit(OP_ASSIGN, vec![ident(&dest), result], line);
                    self.emit(
                        OP_PROPSET,
                        vec![ident(&member), ident("self"), ident(&dest)],
                        line,
                    );
                    return;
                }
                let target_name = self.resolve_name(name);
                let result = self.lower_compound_value(
                    ident(&target_name),
                    &target_ty,
                    arithmetic_op,
                    value,
                    line,
                );
                self.emit(OP_ASSIGN, vec![ident(&target_name), result], line);
            }
            Expr::ArrayAccessExpr { .. } | Expr::DotExpr { .. } => {
                self.lower_element_assignment(target, Some(arithmetic_op), value, line)
            }
            _ => {}
        }
    }

    fn lower_compound_value(
        &mut self,
        current: PexValuePayload,
        target_ty: &PapyrusType,
        op: &str,
        value: &Expr,
        line: u16,
    ) -> PexValuePayload {
        let value_ty = self.type_of_expr(value);
        let result_ty = binary_result_type(op, target_ty, &value_ty);
        let current_cast = if would_cast(target_ty, &result_ty) {
            let index = self.instrs.len();
            self.emit(
                OP_CAST,
                vec![ident(CAST_PLACEHOLDER), current.clone()],
                line,
            );
            Some(index)
        } else {
            None
        };
        let value_base = self.lower_expr(value, line);
        let value_cast = if would_cast(&value_ty, &result_ty) {
            let index = self.instrs.len();
            self.emit(
                OP_CAST,
                vec![ident(CAST_PLACEHOLDER), value_base.clone()],
                line,
            );
            Some(index)
        } else {
            None
        };
        let current_value = match current_cast {
            Some(index) => {
                let temp = self.alloc_temp(&result_ty);
                self.instrs[index].args[0] = ident(&temp);
                ident(&temp)
            }
            None => current,
        };
        let value_value = match value_cast {
            Some(index) => {
                let temp = self.alloc_temp(&result_ty);
                self.instrs[index].args[0] = ident(&temp);
                ident(&temp)
            }
            None => value_base,
        };
        let result = self.alloc_temp(&result_ty);
        self.emit(
            arith_opcode(op, &result_ty),
            vec![ident(&result), current_value, value_value],
            line,
        );
        self.cast_to(ident(&result), result_ty, target_ty, line)
    }

    fn lower_branch(&mut self, cond: &Expr, body: &[Stmt], end: u32, ret_type: &str) {
        let line = cond.pos().line as u16;
        let c = self.lower_expr(cond, line);
        let else_label = self.new_label();
        self.emit_jump(OP_JMPF, Some(c), else_label, line);
        self.enter_block();
        for s in body {
            self.lower_stmt(s, ret_type);
        }
        self.exit_block();
        self.emit_jump(OP_JMP, None, end, self.last_line());
        self.place_label(else_label);
    }

    /// Returns the operand holding `expr`'s result: a literal, an identifier or a temp.
    fn lower_expr(&mut self, expr: &Expr, line: u16) -> PexValuePayload {
        self.lower_expr_with_expected(expr, line, None)
    }

    fn lower_expr_with_expected(
        &mut self,
        expr: &Expr,
        line: u16,
        expected: Option<&PapyrusType>,
    ) -> PexValuePayload {
        match expr {
            Expr::LiteralExpr { value, ty, .. } => literal_value(value, ty),
            Expr::NameExpr { name, .. } => {
                if let Some(member) = self.self_handler_prop(name) {
                    let dest = self.alloc_temp(&self.type_of_expr(expr));
                    self.emit(
                        OP_PROPGET,
                        vec![ident(&member), ident("self"), ident(&dest)],
                        line,
                    );
                    return ident(&dest);
                }
                ident(&self.resolve_name(name))
            }
            Expr::BinaryExpr {
                left, op, right, ..
            } => {
                if op == "&&" || op == "||" {
                    self.lower_logical(op, left, right, line)
                } else if op == "is" {
                    let value = self.lower_expr(left, line);
                    let dest = self.alloc_temp(&PapyrusType::Bool);
                    let Expr::NameExpr { name: ty, .. } = right.as_ref() else { unreachable!() };
                    self.emit(OP_IS, vec![ident(&dest), value, ident(ty)], line);
                    ident(&dest)
                } else if is_comparison(op) {
                    self.lower_comparison(op, left, right, line)
                } else {
                    self.lower_binary(expr, left, op, right, line)
                }
            }
            Expr::UnaryExpr { op, operand, .. } => self.lower_unary(expr, op, operand, line),
            Expr::CastExpr {
                expr: inner,
                target_type,
                ..
            } => {
                // Stock (FO4 and Starfield) emits the CAST for an explicit `as` even when the operand already has the target type.
                let v = self.lower_expr(inner, line);
                let dest = self.alloc_temp(&parse_ty(target_type));
                self.emit(OP_CAST, vec![ident(&dest), v], line);
                ident(&dest)
            }
            Expr::ArrayAccessExpr { array, index, .. } => {
                let arr = self.lower_expr(array, line);
                let idx = self.lower_expr(index, line);
                let elem = self.type_of_expr(expr);
                let dest = self.alloc_temp(&elem);
                self.emit(OP_ARRAYGETELEMENT, vec![ident(&dest), arr, idx], line);
                ident(&dest)
            }
            Expr::NewArrayExpr { size, .. } => {
                let n = self.lower_expr(size, line);
                let dest = self.alloc_temp(&self.type_of_expr(expr));
                self.emit(OP_ARRAYCREATE, vec![ident(&dest), n], line);
                ident(&dest)
            }
            Expr::DotExpr { object, member, .. }
                if member.eq_ignore_ascii_case("Length")
                    && matches!(self.type_of_expr(object), PapyrusType::Array(_)) =>
            {
                let arr = self.lower_expr(object, line);
                let dest = self.alloc_temp(&PapyrusType::Int);
                self.emit(OP_ARRAYLENGTH, vec![ident(&dest), arr], line);
                ident(&dest)
            }
            Expr::DotExpr { object, member, .. } => {
                let obj_ty = self.type_of_expr(object);
                if let Some(mty) = self.struct_member_ty(&obj_ty.to_string(), member) {
                    let obj = self.lower_expr(object, line);
                    let dest = self.alloc_temp(&mty);
                    self.emit(OP_STRUCTGET, vec![ident(&dest), obj, ident(member)], line);
                    ident(&dest)
                } else {
                    // Another object's property goes through PROPGET; a self auto-property read is a NameExpr on its backing var.
                    let obj = self.lower_expr(object, line);
                    let dest = self.alloc_temp(&self.type_of_expr(expr));
                    self.emit(OP_PROPGET, vec![ident(member), obj, ident(&dest)], line);
                    ident(&dest)
                }
            }
            Expr::CallExpr {
                function,
                args,
                arg_names,
                ..
            } => {
                // `new <Struct>` parses as a synthetic call.
                if let Some(struct_ty) = function.strip_prefix("new ") {
                    let dest = self.alloc_temp(&PapyrusType::Object(struct_ty.to_string()));
                    self.emit(OP_STRUCTCREATE, vec![ident(&dest)], line);
                    ident(&dest)
                } else {
                    self.lower_self_call(function, args, arg_names, line)
                }
            }
            Expr::DotCallExpr {
                object,
                method,
                args,
                arg_names,
                ..
            } => self.lower_dot_call(object, method, args, arg_names, line, expected),
            _ => PexValuePayload {
                value_type: VT_NONE,
                data: serde_json::Value::Null,
            },
        }
    }

    fn lower_expr_for_target(
        &mut self,
        expr: &Expr,
        line: u16,
        target: &PapyrusType,
    ) -> PexValuePayload {
        let v = self.lower_expr_with_expected(expr, line, Some(target));
        let from = if self.is_unresolved_static_dot_call(expr) {
            target.clone()
        } else {
            self.type_of_expr(expr)
        };
        self.cast_to(v, from, target, line)
    }

    /// `F(args)` with no receiver: a same-script global (CALLSTATIC) or a method on `self`.
    fn lower_self_call(
        &mut self,
        function: &str,
        args: &[Expr],
        arg_names: &[Option<String>],
        line: u16,
    ) -> PexValuePayload {
        let owner = self.ast.name.clone();
        // A bare call not found on self or its hierarchy may be an imported global (`Import Utility` + `RandomFloat(...)`):
        // emit a static call on the imported script.
        if self.resolve_callee(&owner, function).is_none() {
            let imports = self.import_names();
            if let Some((script, _)) = self.resolver.find_imported_global(&imports, function) {
                return self.build_call(
                    CallRecv::Static(script.clone()),
                    &script,
                    function,
                    args,
                    arg_names,
                    line,
                    None,
                );
            }
        }
        self.build_call(
            CallRecv::SelfObj,
            &owner,
            function,
            args,
            arg_names,
            line,
            None,
        )
    }

    fn import_names(&self) -> Vec<String> {
        self.ast
            .imports
            .iter()
            .map(|i| i.script_name.clone())
            .collect()
    }

    fn lower_dot_call(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[Expr],
        arg_names: &[Option<String>],
        line: u16,
        expected: Option<&PapyrusType>,
    ) -> PexValuePayload {
        if matches!(self.type_of_expr(object), PapyrusType::Array(_)) {
            if let Some(v) = self.lower_array_method(object, method, args, line) {
                return v;
            }
        }
        match object {
            Expr::ParentExpr { .. } => {
                let parent = self.parent_name();
                self.build_call(
                    CallRecv::Parent,
                    &parent,
                    method,
                    args,
                    arg_names,
                    line,
                    None,
                )
            }
            // A bare name that names a script rather than a value is a static call (`Utility.Wait(1.0)`).
            Expr::NameExpr { name, .. } if self.is_static_call_name(name) => self.build_call(
                CallRecv::Static(name.clone()),
                name,
                method,
                args,
                arg_names,
                line,
                expected,
            ),
            _ => {
                let obj = self.lower_expr(object, line);
                let owner = type_name(&self.type_of_expr(object)).unwrap_or_default();
                self.build_call(
                    CallRecv::Obj(obj),
                    &owner,
                    method,
                    args,
                    arg_names,
                    line,
                    None,
                )
            }
        }
    }

    /// Stock casts a struct-search value to the searched member's type first.
    fn cast_to_struct_member(
        &mut self,
        array: &Expr,
        member: &PexValuePayload,
        value: PexValuePayload,
        value_expr: &Expr,
        line: u16,
    ) -> PexValuePayload {
        let member_ty = match (self.type_of_expr(array), member.data.as_str()) {
            (PapyrusType::Array(elem), Some(name)) => self.struct_member_ty(&elem.to_string(), name),
            _ => None,
        };
        match member_ty {
            Some(ty) => self.cast_to(value, self.type_of_expr(value_expr), &ty, line),
            None => value,
        }
    }

    /// Array built-ins (`Find`/`RFind`/`FindStruct`/`RFindStruct`/`Add`/`Insert`/`Remove`/`RemoveLast`/`Clear`) lower to
    /// dedicated array opcodes, not CALLMETHOD. The receiver and provided args are lowered before the result temp is
    /// minted, matching stock temp numbering. Omitted optional args take stock defaults (`Find`/`FindStruct` start at
    /// 0, the reverse variants at -1, `Add`/`Remove` count 1). Returns `None` for any other method.
    fn lower_array_method(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[Expr],
        line: u16,
    ) -> Option<PexValuePayload> {
        let m = method.to_ascii_lowercase();
        if !matches!(
            m.as_str(),
            "find"
                | "rfind"
                | "findstruct"
                | "rfindstruct"
                | "getallmatchingstructs"
                | "add"
                | "insert"
                | "remove"
                | "removelast"
                | "clear"
        ) {
            return None;
        }
        let arr = self.lower_expr(object, line);
        let elem_ty = match (m.as_str(), self.type_of_expr(object)) {
            ("find" | "rfind" | "add" | "insert", PapyrusType::Array(elem)) => *elem,
            _ => PapyrusType::None,
        };
        let mut lowered: Vec<PexValuePayload> = Vec::with_capacity(args.len());
        // Two-stage temps as in `build_call`: the element's CAST runs before the second argument, its temp is numbered after it.
        let mut elem_cast = None;
        for (i, arg) in args.iter().enumerate() {
            let value = self.lower_expr(arg, line);
            if i == 0 && would_cast(&self.type_of_expr(arg), &elem_ty) {
                elem_cast = Some(self.instrs.len());
                self.emit(OP_CAST, vec![ident(CAST_PLACEHOLDER), value.clone()], line);
            }
            lowered.push(value);
        }
        if let Some(cast) = elem_cast {
            let dest = ident(&self.alloc_temp(&elem_ty));
            self.instrs[cast].args[0] = dest.clone();
            lowered[0] = dest;
        }
        Some(match m.as_str() {
            "find" | "rfind" => {
                let elem = lowered.first().cloned()?;
                let start = lowered
                    .get(1)
                    .cloned()
                    .unwrap_or_else(|| int_value(if m == "find" { 0 } else { -1 }));
                let dest = self.alloc_temp(&PapyrusType::Int);
                let op = if m == "find" {
                    OP_ARRAYFINDELEMENT
                } else {
                    OP_ARRAYRFINDELEMENT
                };
                self.emit(op, vec![arr, ident(&dest), elem, start], line);
                ident(&dest)
            }
            // Starfield: `arr.GetAllMatchingStructs(member, value, start = 0, end = -1)`.
            "getallmatchingstructs" => {
                let member = lowered.first().cloned()?;
                let value = lowered.get(1).cloned()?;
                let value = self.cast_to_struct_member(object, &member, value, &args[1], line);
                let start = lowered.get(2).cloned().unwrap_or_else(|| int_value(0));
                let end = lowered.get(3).cloned().unwrap_or_else(|| int_value(-1));
                let dest = self.alloc_temp(&self.type_of_expr(object));
                self.emit(OP_ARRAYGETALLMATCHINGSTRUCTS, vec![arr, ident(&dest), member, value, start, end], line);
                ident(&dest)
            }
            "findstruct" | "rfindstruct" => {
                let member = lowered.first().cloned()?;
                let value = lowered.get(1).cloned()?;
                let value = self.cast_to_struct_member(object, &member, value, &args[1], line);
                let start = lowered
                    .get(2)
                    .cloned()
                    .unwrap_or_else(|| int_value(if m == "findstruct" { 0 } else { -1 }));
                let dest = self.alloc_temp(&PapyrusType::Int);
                let op = if m == "findstruct" {
                    OP_ARRAYFINDSTRUCT
                } else {
                    OP_ARRAYRFINDSTRUCT
                };
                self.emit(op, vec![arr, ident(&dest), member, value, start], line);
                ident(&dest)
            }
            // The mutators are void: stock still declares the shared `::nonevar` sentinel for the discarded result, so touch
            // `nonevar()`.
            "add" => {
                let elem = lowered.first().cloned()?;
                let count = lowered.get(1).cloned().unwrap_or_else(|| int_value(1));
                self.emit(OP_ARRAYADD, vec![arr, elem, count], line);
                self.nonevar()
            }
            "insert" => {
                let elem = lowered.first().cloned()?;
                let index = lowered.get(1).cloned()?;
                self.emit(OP_ARRAYINSERT, vec![arr, elem, index], line);
                self.nonevar()
            }
            "remove" => {
                let index = lowered.first().cloned()?;
                let count = lowered.get(1).cloned().unwrap_or_else(|| int_value(1));
                self.emit(OP_ARRAYREMOVE, vec![arr, index, count], line);
                self.nonevar()
            }
            "removelast" => {
                self.emit(OP_ARRAYREMOVELAST, vec![arr], line);
                self.nonevar()
            }
            "clear" => {
                self.emit(OP_ARRAYCLEAR, vec![arr], line);
                self.nonevar()
            }
            _ => unreachable!(),
        })
    }

    /// Resolves the callee signature up the receiver's hierarchy, casts provided args to their param types, then fills
    /// omitted trailing params with defaults (stock always materializes every parameter). A void callee's result
    /// lands in `::nonevar`, else in a fresh typed temp.
    fn build_call(
        &mut self,
        recv: CallRecv,
        owner_type: &str,
        method: &str,
        provided: &[Expr],
        arg_names: &[Option<String>],
        line: u16,
        ret_hint: Option<&PapyrusType>,
    ) -> PexValuePayload {
        let sig = self.resolve_callee(owner_type, method);
        let unresolved = sig.is_none();
        let (ret_decl, params, is_global) = match sig {
            Some(s) => (type_string_for_decl(&s.return_type), s.params, s.is_global),
            None => ("None".to_string(), Vec::new(), false),
        };

        // Named args (`Name = expr`) bind by parameter name, allowing out-of-order and gap-skipping; unnamed args fill the
        // remaining slots positionally. `None` means the parameter takes its default.
        let use_names = !params.is_empty() && arg_names.iter().any(|n| n.is_some());
        let slot_src: Vec<Option<usize>> = if use_names {
            let mut slots: Vec<Option<usize>> = vec![None; params.len()];
            let mut next_pos = 0usize;
            for (i, nm) in arg_names.iter().enumerate() {
                match nm {
                    Some(name) => {
                        if let Some(j) = params
                            .iter()
                            .position(|p| p.name.eq_ignore_ascii_case(name))
                        {
                            slots[j] = Some(i);
                        }
                    }
                    None => {
                        while next_pos < slots.len() && slots[next_pos].is_some() {
                            next_pos += 1;
                        }
                        if next_pos < slots.len() {
                            slots[next_pos] = Some(i);
                            next_pos += 1;
                        }
                    }
                }
            }
            slots
        } else {
            // Positional: provided args fill slots 0..n, then trailing params take their default until one has none.
            let mut v: Vec<Option<usize>> = (0..provided.len()).map(Some).collect();
            for p in params.iter().skip(provided.len()) {
                if p.default.is_some() {
                    v.push(None);
                } else {
                    break;
                }
            }
            v
        };

        let none = PexValuePayload {
            value_type: VT_NONE,
            data: serde_json::Value::Null,
        };
        let mut args: Vec<PexValuePayload> = vec![none; slot_src.len()];
        // PCompiler's two-stage temp model: the TypeWalker numbers every argument-base temp before any parameter-cast
        // temp, while PapyrusGen emits the casts interleaved. So each needed cast is emitted in place against a
        // placeholder and the cast temps are numbered in slot order once all bases are minted. `Reg(GetPlayer(),
        // GetActorRef(), n)` gives locals [actor, actor, ScriptObject, ScriptObject], not the interleaved order.
        let mut deferred_casts: Vec<(usize, usize, PapyrusType)> = Vec::new();
        for (slot, src) in slot_src.iter().enumerate() {
            let Some(i) = src else { continue };
            let a = &provided[*i];
            let v = self.lower_expr(a, line);
            match params.get(slot) {
                Some(p) => {
                    let from = self.type_of_expr(a);
                    let to = parse_ty(&p.ty);
                    if type_eq_ci(&from, &to)
                        || to == PapyrusType::None
                        || (is_string_like(&from) && is_string_like(&to))
                    {
                        args[slot] = v;
                    } else {
                        let idx = self.instrs.len();
                        self.emit(OP_CAST, vec![ident(CAST_PLACEHOLDER), v], line);
                        deferred_casts.push((slot, idx, to));
                        args[slot] = ident(CAST_PLACEHOLDER);
                    }
                }
                None => args[slot] = v,
            }
        }
        for (slot, idx, to) in deferred_casts {
            let dest = self.alloc_temp(&to);
            self.instrs[idx].args[0] = ident(&dest);
            args[slot] = ident(&dest);
        }
        // Unprovided slots materialize the parameter's default value: a constant (including a negated numeric literal)
        // folds to a literal operand instead of an INEG/FNEG temp.
        for (slot, src) in slot_src.iter().enumerate() {
            if src.is_none() {
                if let Some(d) = params.get(slot).and_then(|p| p.default.as_ref()) {
                    args[slot] = const_value(d).unwrap_or_else(|| self.lower_expr(d, line));
                }
            }
        }

        // A CustomEventName literal is emitted as `<declaringscript_lc>_<EventName>`. The declaring script is the akSender
        // (1st arg) type for (Un)RegisterForCustomEvent and the receiver type for SendCustomEvent.
        let custom_event = match method.to_ascii_lowercase().as_str() {
            "registerforcustomevent" | "unregisterforcustomevent" => provided
                .first()
                .map(|e| (1usize, type_name(&self.type_of_expr(e)).unwrap_or_default())),
            "sendcustomevent" => Some((0usize, owner_type.to_string())),
            _ => None,
        };
        if let Some((idx, owner)) = custom_event {
            if !owner.is_empty() {
                if let Some(arg) = args.get_mut(idx) {
                    if arg.value_type == VT_STRING {
                        if let serde_json::Value::String(s) = &arg.data {
                            arg.data = serde_json::Value::String(format!(
                                "{}_{}",
                                owner.to_ascii_lowercase(),
                                s
                            ));
                        }
                    }
                }
            }
        }

        let dest = if ret_decl == "None" {
            match ret_hint.filter(|_| unresolved) {
                Some(ty) if *ty != PapyrusType::None => ident(&self.alloc_temp(ty)),
                _ => self.nonevar(),
            }
        } else {
            ident(&self.alloc_temp(&parse_ty(&ret_decl)))
        };
        let argc = int_value(args.len() as i64);

        let m = self.intern_ident(method);
        let mut head = match &recv {
            CallRecv::Parent => vec![ident(&m), dest.clone(), argc],
            CallRecv::Obj(obj) => vec![ident(&m), obj.clone(), dest.clone(), argc],
            CallRecv::SelfObj if is_global => {
                vec![
                    ident(&self.emitted_script_name()),
                    ident(&m),
                    dest.clone(),
                    argc,
                ]
            }
            CallRecv::SelfObj => vec![ident(&m), ident("self"), dest.clone(), argc],
            CallRecv::Static(script) => {
                let recv_ty = cased_type(script, &self.parent_name());
                vec![ident(&recv_ty), ident(&m), dest.clone(), argc]
            }
        };
        head.extend(args);
        let opcode = match recv {
            CallRecv::Parent => OP_CALLPARENT,
            CallRecv::Obj(_) => OP_CALLMETHOD,
            CallRecv::SelfObj if is_global => OP_CALLSTATIC,
            CallRecv::SelfObj => OP_CALLMETHOD,
            CallRecv::Static(_) => OP_CALLSTATIC,
        };
        self.emit(opcode, head, line);
        dest
    }

    /// Resolves a method up the owner's hierarchy. Same-script callees come from the AST; others are resolved by
    /// parsing their source.
    fn resolve_callee(&self, owner_type: &str, method: &str) -> Option<CalleeSig> {
        // The script being compiled is not in the import path: resolve its own methods from the AST and walk its
        // ancestors from its parent.
        let chain: Vec<String> = if owner_type.eq_ignore_ascii_case(&self.ast.name) {
            if let Some(f) = self.lookup_function(method) {
                return Some(CalleeSig::from_def(f));
            }
            match self.ast.parent.as_deref() {
                Some(p) if !p.is_empty() => {
                    let mut c = vec![p.to_string()];
                    c.extend(self.resolver.get_hierarchy(p));
                    c
                }
                _ => Vec::new(),
            }
        } else {
            let mut c = vec![owner_type.to_string()];
            c.extend(self.resolver.get_hierarchy(owner_type));
            c
        };
        for script in chain {
            if let Some(ast) = self.resolver.parsed(&script) {
                if let Some(f) = ast
                    .functions
                    .iter()
                    .find(|f| f.name.eq_ignore_ascii_case(method))
                {
                    let mut sig = CalleeSig::from_def(f);
                    (sig.return_type, sig.params) = self.resolver.signature(&ast, f);
                    return Some(sig);
                }
            }
        }
        None
    }

    fn is_value_name(&self, name: &str) -> bool {
        let k = name.to_lowercase();
        self.scope.contains_key(&k) || self.members.contains_key(&k)
    }

    fn is_static_call_name(&self, name: &str) -> bool {
        !self.is_value_name(name) && (name.contains(':') || self.resolver.script_exists(name))
    }

    fn is_unresolved_static_dot_call(&self, expr: &Expr) -> bool {
        match expr {
            Expr::DotCallExpr { object, method, .. } => match object.as_ref() {
                Expr::NameExpr { name, .. } if self.is_static_call_name(name) => {
                    self.resolve_callee(name, method).is_none()
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn lookup_function(&self, name: &str) -> Option<&'a FunctionDef> {
        self.ast
            .functions
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
    }

    /// A bare name that is a property with no backing variable returns its declared casing, since the read must go
    /// through PROPGET. Locals, params and script variables shadow properties (same precedence as `resolve_name`).
    fn self_handler_prop(&self, name: &str) -> Option<String> {
        if name.eq_ignore_ascii_case("self") {
            return None;
        }
        let lc = name.to_lowercase();
        if self.local_aliases.contains_key(&lc)
            || self.local_names.contains_key(&lc)
            || self.scope.contains_key(&lc)
        {
            return None;
        }
        self.handler_props.get(&lc).cloned()
    }

    fn resolve_name(&self, name: &str) -> String {
        // The `self` keyword is emitted lowercased (stock compiler).
        if name.eq_ignore_ascii_case("self") {
            return "self".to_string();
        }
        let lc = name.to_lowercase();
        if let Some(alias) = self.local_aliases.get(&lc) {
            return alias.clone();
        }
        if let Some(decl) = self.local_names.get(&lc) {
            return decl.clone();
        }
        self.prop_vars
            .get(&lc)
            .cloned()
            .or_else(|| self.ident_casing.get(&lc).cloned())
            .unwrap_or_else(|| name.to_string())
    }

    /// A later re-declaration of the same (lowercased) name is shadow-mangled to `::mangled_<name>_<N>`
    /// (PapyrusGen.MangleFunctionVariables), aliased only until the current block exits.
    fn declare_local(&mut self, stmt: &Stmt, name: &str) -> String {
        let lc = name.to_lowercase();
        let planned = self.planned_locals.get(&(stmt as *const Stmt as usize)).cloned();
        match planned {
            Some(mangled) if mangled.starts_with("::mangled_") => {
                let old = self.local_aliases.insert(lc.clone(), mangled.clone());
                if let Some(frame) = self.block_stack.last_mut() {
                    frame.mangle_restores.push((lc, old));
                }
                mangled
            }
            _ => {
                self.local_names.insert(lc, name.to_string());
                name.to_string()
            }
        }
    }

    /// Decide every local's emitted name the way PapyrusGen.MangleFunctionVariables
    /// walks a function: a block's own declarations first, then its nested blocks.
    fn plan_local_names(&mut self, stmts: &[Stmt]) {
        for s in stmts {
            if let Stmt::LocalVarStmt { name, .. } = s {
                let lc = name.to_lowercase();
                let emitted = if self.declared_locals.insert(lc.clone()) {
                    name.to_string()
                } else {
                    self.mangle_counter += 1;
                    format!("::mangled_{}_{}", lc, self.mangle_counter - 1)
                };
                self.planned_locals.insert(s as *const Stmt as usize, emitted);
            }
        }
        for s in stmts {
            match s {
                Stmt::IfStmt { body, elseif_clauses, else_body, .. } => {
                    self.plan_local_names(body);
                    for c in elseif_clauses {
                        self.plan_local_names(&c.body);
                    }
                    self.plan_local_names(else_body);
                }
                Stmt::WhileStmt { body, .. } => self.plan_local_names(body),
                Stmt::GuardStmt { body, else_body, .. } => {
                    self.plan_local_names(body);
                    self.plan_local_names(else_body);
                }
                _ => {}
            }
        }
    }

    /// The shared `::nonevar` (None) sentinel, allocated lazily.
    fn nonevar(&mut self) -> PexValuePayload {
        if !self.nonevar_used {
            self.nonevar_used = true;
            // Minted in the current code block in encounter order like any temp (PCompiler GenerateTempVariable), not hoisted
            // to the function root.
            self.block_stack
                .last_mut()
                .unwrap()
                .temps
                .push(PexLocalPayload {
                    name: "::nonevar".to_string(),
                    ty: "None".to_string(),
                });
        }
        ident("::nonevar")
    }

    fn lower_binary(
        &mut self,
        node: &Expr,
        left: &Expr,
        op: &str,
        right: &Expr,
        line: u16,
    ) -> PexValuePayload {
        let result_ty = self.type_of_node(node);

        let lt = self.type_of_expr(left);
        let rt = self.type_of_expr(right);
        let (left_v, right_v) = self.lower_binop_operands(left, lt, right, rt, &result_ty, line);

        let opcode = arith_opcode(op, &result_ty);
        let dest = self.alloc_temp(&result_ty);
        self.emit(opcode, vec![ident(&dest), left_v, right_v], line);
        ident(&dest)
    }

    /// `!=` is `CMP_EQ` followed by `NOT`.
    fn lower_comparison(
        &mut self,
        op: &str,
        left: &Expr,
        right: &Expr,
        line: u16,
    ) -> PexValuePayload {
        let lt = self.type_of_expr(left);
        let rt = self.type_of_expr(right);
        let resolver = self.resolver;
        let common = common_compare_type(&lt, &rt, &|child, parent| {
            resolver.get_hierarchy(child).iter().any(|s| s.eq_ignore_ascii_case(parent))
        });
        let (lv, rv) = self.lower_binop_operands(left, lt, right, rt, &common, line);
        let dest = self.alloc_temp(&PapyrusType::Bool);
        let opcode = match op {
            "==" | "!=" => OP_CMP_EQ,
            "<" => OP_CMP_LT,
            "<=" => OP_CMP_LE,
            ">" => OP_CMP_GT,
            ">=" => OP_CMP_GE,
            _ => OP_CMP_EQ,
        };
        self.emit(opcode, vec![ident(&dest), lv, rv], line);
        if op == "!=" {
            self.emit(OP_NOT, vec![ident(&dest), ident(&dest)], line);
        }
        ident(&dest)
    }

    /// Short-circuit `&&`/`||` into one `Bool` temp: the left side is moved in via `CAST`, a conditional jump skips the
    /// right side, and the right side is moved into the same temp.
    fn lower_logical(&mut self, op: &str, left: &Expr, right: &Expr, line: u16) -> PexValuePayload {
        // The type-walker mints the result temp in post-order, after both operands' temps, but the CAST and jump need it
        // earlier. Emit them against a placeholder and back-patch once the result temp exists.
        let placeholder = ident("::__logical_dest");
        let lv = self.lower_expr(left, line);
        let cast_l = self.instrs.len();
        self.emit(OP_CAST, vec![placeholder.clone(), lv], line);
        let end = self.new_label();
        let jop = if op == "&&" { OP_JMPF } else { OP_JMPT };
        let jump = self.instrs.len();
        self.emit_jump(jop, Some(placeholder), end, line);
        let rv = self.lower_expr(right, line);
        let dest = self.alloc_temp(&PapyrusType::Bool);
        self.emit(OP_CAST, vec![ident(&dest), rv], line);
        self.place_label(end);
        self.instrs[cast_l].args[0] = ident(&dest);
        self.instrs[jump].args[0] = ident(&dest);
        ident(&dest)
    }

    fn lower_unary(&mut self, node: &Expr, op: &str, operand: &Expr, line: u16) -> PexValuePayload {
        let ov = self.lower_expr(operand, line);
        match op {
            "!" => {
                let dest = self.alloc_temp(&PapyrusType::Bool);
                self.emit(OP_NOT, vec![ident(&dest), ov], line);
                ident(&dest)
            }
            "-" => {
                // Stock (no -optimize) does not constant-fold a negated literal in an expression: `-1` emits INEG into a temp.
                // Only materialized default values fold (see `const_value`).
                let ty = self.type_of_node(node);
                let opcode = if ty == PapyrusType::Float {
                    OP_FNEG
                } else {
                    OP_INEG
                };
                let dest = self.alloc_temp(&ty);
                self.emit(opcode, vec![ident(&dest), ov], line);
                ident(&dest)
            }
            _ => ov,
        }
    }

    fn new_label(&mut self) -> u32 {
        let l = self.label_counter;
        self.label_counter += 1;
        l
    }

    fn place_label(&mut self, id: u32) {
        self.labels.insert(id, self.instrs.len());
    }

    fn emit_jump(&mut self, opcode: u8, cond: Option<PexValuePayload>, target: u32, line: u16) {
        let mut args = Vec::new();
        if let Some(c) = cond {
            args.push(c);
        }
        args.push(int_value(0)); // placeholder offset, resolved in `resolve_jumps`
        let idx = self.instrs.len();
        self.instrs.push(PexInstructionPayload { opcode, args });
        self.debug_lines.push(line);
        self.pending_jumps.push((idx, target));
    }

    /// Back-patches each pending jump to a relative offset (`target - self`).
    fn resolve_jumps(&mut self) {
        for (idx, target) in std::mem::take(&mut self.pending_jumps) {
            let dest = self.labels[&target] as i64;
            let offset = dest - idx as i64;
            let args = &mut self.instrs[idx].args;
            let last = args.len() - 1;
            args[last] = int_value(offset);
        }
    }

    /// Source line of the last emitted instruction; the exe tags synthesized trailing and back jumps with it.
    fn last_line(&self) -> u16 {
        self.debug_lines.last().copied().unwrap_or(0)
    }

    fn cast_to(
        &mut self,
        value: PexValuePayload,
        from: PapyrusType,
        to: &PapyrusType,
        line: u16,
    ) -> PexValuePayload {
        // Case-insensitive: an import may spell a type differently from the declaration (`Actor` vs `actor`), and an exact
        // compare would mint a no-op CAST that shifts every later temp number.
        if type_eq_ci(&from, to) || *to == PapyrusType::None {
            return value;
        }
        // CustomEventName is `string` in bytecode, so coercing between them is identity: stock passes the event-name
        // literal to RegisterForCustomEvent / SendCustomEvent with no CAST or temp.
        if is_string_like(&from) && is_string_like(to) {
            return value;
        }
        let dest = self.alloc_temp(to);
        self.emit(OP_CAST, vec![ident(&dest), value], line);
        ident(&dest)
    }

    /// The type-walker numbers each operand's cast temp after both operand bases, while PapyrusGen emits the CAST in
    /// operand position: emit each cast against a placeholder dest and number the temps once both bases exist.
    fn lower_binop_operands(
        &mut self,
        left: &Expr,
        lt: PapyrusType,
        right: &Expr,
        rt: PapyrusType,
        common: &PapyrusType,
        line: u16,
    ) -> (PexValuePayload, PexValuePayload) {
        let lv_base = self.lower_expr(left, line);
        let l_idx = if would_cast(&lt, common) {
            let i = self.instrs.len();
            self.emit(
                OP_CAST,
                vec![ident(CAST_PLACEHOLDER), lv_base.clone()],
                line,
            );
            Some(i)
        } else {
            None
        };
        let rv_base = self.lower_expr(right, line);
        let r_idx = if would_cast(&rt, common) {
            let i = self.instrs.len();
            self.emit(
                OP_CAST,
                vec![ident(CAST_PLACEHOLDER), rv_base.clone()],
                line,
            );
            Some(i)
        } else {
            None
        };
        let lv = match l_idx {
            Some(i) => {
                let t = self.alloc_temp(common);
                self.instrs[i].args[0] = ident(&t);
                ident(&t)
            }
            None => lv_base,
        };
        let rv = match r_idx {
            Some(i) => {
                let t = self.alloc_temp(common);
                self.instrs[i].args[0] = ident(&t);
                ident(&t)
            }
            None => rv_base,
        };
        (lv, rv)
    }

    fn alloc_temp(&mut self, ty: &PapyrusType) -> String {
        // A struct's bare and qualified spellings share temps.
        let ty = self.resolver.qualify_type(self.ast, &ty.to_string());
        let key = ty.to_lowercase();
        if let Some(list) = self.unused_temps.get_mut(&key) {
            if !list.is_empty() {
                return list.remove(0);
            }
        }
        let name = format!("::temp{}", self.temp_counter);
        self.temp_counter += 1;
        let frame = self.block_stack.last_mut().unwrap();
        frame.temps.push(PexLocalPayload {
            name: name.clone(),
            ty,
        });
        frame.ptemp.push((name.clone(), key));
        name
    }

    /// Returns the innermost block's temps to the function-global free-list (PCompiler `MarkAllTempVarsAsUnused`),
    /// run after each statement.
    fn mark_all_temps_unused(&mut self) {
        let ptemp = self.block_stack.last().unwrap().ptemp.clone();
        for (name, key) in ptemp {
            let list = self.unused_temps.entry(key).or_default();
            if !list.contains(&name) {
                list.push(name);
            }
        }
    }

    fn enter_block(&mut self) {
        self.block_stack.push(BlockFrame::default());
    }

    /// Pops the current block and attaches its flattened locals to the parent at the parent's current position.
    fn exit_block(&mut self) {
        let mut frame = self.block_stack.pop().unwrap();
        for (lc, old) in std::mem::take(&mut frame.mangle_restores).into_iter().rev() {
            match old {
                Some(v) => self.local_aliases.insert(lc, v),
                None => self.local_aliases.remove(&lc),
            };
        }
        let flat = frame.flatten();
        self.block_stack
            .last_mut()
            .unwrap()
            .entries
            .push(LocalEntry::Block(flat));
    }

    fn emit(&mut self, opcode: u8, args: Vec<PexValuePayload>, line: u16) {
        self.instrs.push(PexInstructionPayload { opcode, args });
        self.debug_lines.push(line);
    }

    fn type_of_expr(&self, expr: &Expr) -> PapyrusType {
        let tc_ty = self
            .expr_ids
            .get(&(expr as *const Expr as usize))
            .and_then(|id| self.tc.types.get(*id))
            .cloned();
        match tc_ty {
            Some(t) if t != PapyrusType::None => t,
            // Typeck runs with an empty script DB in the golden tests, so same-script calls and `.Length` come back
            // unresolved; fall back to inference for the kinds we lower.
            _ => self.infer_type(expr),
        }
    }

    fn infer_type(&self, expr: &Expr) -> PapyrusType {
        match expr {
            Expr::LiteralExpr { ty, .. } => parse_ty(ty),
            Expr::NameExpr { name, .. } => {
                let key = name.to_lowercase();
                self.scope
                    .get(&key)
                    .or_else(|| self.members.get(&key))
                    .cloned()
                    .unwrap_or(PapyrusType::None)
            }
            Expr::CallExpr { function, .. } if function.starts_with("new ") => {
                parse_ty(&function["new ".len()..])
            }
            Expr::CallExpr { function, .. } => match self.lookup_function(function) {
                Some(f) => {
                    let s = type_string_for_decl(&f.return_type);
                    if s == "None" {
                        PapyrusType::None
                    } else {
                        parse_ty(&s)
                    }
                }
                None => PapyrusType::None,
            },
            Expr::DotExpr { object, member, .. }
                if member.eq_ignore_ascii_case("Length")
                    && matches!(self.type_of_expr(object), PapyrusType::Array(_)) =>
            {
                PapyrusType::Int
            }
            Expr::DotExpr { object, member, .. }
                if self
                    .struct_member_ty(&self.type_of_expr(object).to_string(), member)
                    .is_some() =>
            {
                self.struct_member_ty(&self.type_of_expr(object).to_string(), member)
                    .unwrap()
            }
            // Resolve the property's type up the receiver script's hierarchy so PROPGET/PROPSET temps are typed.
            Expr::DotExpr { object, member, .. } => {
                let obj_ty = self.type_of_expr(object);
                type_name(&obj_ty)
                    .and_then(|script| self.resolver.get_hierarchy_property_type(&script, member))
                    .map(|ty| parse_ty(&ty))
                    .unwrap_or(PapyrusType::None)
            }
            _ => PapyrusType::None,
        }
    }

    /// Members of a same-script struct named by `type_name` (bare or the qualified `thisscript#struct` spelling).
    fn struct_members(&self, type_name: &str) -> Option<&[StructMemberDef]> {
        let base = type_name.trim_end_matches("[]");
        let (script, sname) = match base.split_once('#') {
            Some((sc, sn)) => (Some(sc), sn),
            None => (None, base),
        };
        if let Some(sc) = script {
            if !sc.eq_ignore_ascii_case(&self.ast.name) {
                return None;
            }
        }
        self.ast
            .structs
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(sname))
            .map(|s| s.members.as_slice())
    }

    fn struct_member_ty(&self, type_name: &str, member: &str) -> Option<PapyrusType> {
        match self.struct_members(type_name) {
            Some(members) => members
                .iter()
                .find(|m| m.name.eq_ignore_ascii_case(member))
                .map(|m| parse_ty(&m.ty)),
            None => self
                .resolver
                .get_struct_member_type(type_name.trim_end_matches("[]"), member)
                .map(|t| parse_ty(&t)),
        }
    }

    fn type_of_node(&self, node: &Expr) -> PapyrusType {
        self.type_of_expr(node)
    }

    /// User-flag names come first (keeping the slice byte-identical), then every content string in first-use order.
    /// Parity does not depend on the order: the golden comparison sorts it.
    fn build_string_table(
        &self,
        user_flags: &[PexUserFlagPayload],
        object: &PexObjectPayload,
        debug: Option<&PexDebugInfoPayload>,
    ) -> Vec<String> {
        let mut it = Interner::default();
        for uf in user_flags {
            it.add(&uf.name);
        }
        it.add(&object.name);
        it.add(&object.parent);
        it.add(&object.docstring);
        it.add(&object.auto_state);
        for v in &object.variables {
            it.add(&v.name);
            it.add(&v.ty);
            if v.data.value_type == VT_STRING {
                if let Some(s) = v.data.data.as_str() {
                    it.add(s);
                }
            }
        }
        for g in &object.guards {
            it.add(g);
        }
        for p in &object.properties {
            it.add(&p.name);
            it.add(&p.ty);
            it.add(&p.docstring);
            it.add(&p.auto_var);
            // Handler getter/setter functions carry no stored name (the reader
            // fabricates `get_`/`set_`), so intern only their body strings.
            if let Some(g) = &p.getter {
                intern_function_strings(&mut it, g);
            }
            if let Some(s) = &p.setter {
                intern_function_strings(&mut it, s);
            }
        }
        for s in &object.structs {
            it.add(&s.name);
            for m in &s.members {
                it.add(&m.ty);
                it.add(&m.name);
                it.add(&m.docstring);
                if m.data.value_type == VT_STRING {
                    if let Some(s) = m.data.data.as_str() {
                        it.add(s);
                    }
                }
            }
        }
        for st in &object.states {
            it.add(&st.name);
            for f in &st.functions {
                it.add(&f.name);
                intern_function_strings(&mut it, f);
            }
        }
        if let Some(d) = debug {
            for f in &d.functions {
                it.add(&f.object_name);
                it.add(&f.state_name);
                it.add(&f.function_name);
            }
            for g in &d.property_groups {
                it.add(&g.object_name);
                it.add(&g.group_name);
                it.add(&g.docstring);
                for n in &g.property_names {
                    it.add(n);
                }
            }
        }
        it.order
    }
}

enum CallRecv {
    /// `CALLMETHOD` on `self`, or `CALLSTATIC` on this script when the callee is a same-script global.
    SelfObj,
    Static(String),
    Obj(PexValuePayload),
    Parent,
}

struct CalleeSig {
    return_type: String,
    params: Vec<Parameter>,
    is_global: bool,
}

impl CalleeSig {
    fn from_def(f: &FunctionDef) -> Self {
        CalleeSig {
            return_type: f.return_type.clone(),
            params: f.params.clone(),
            is_global: f.is_global,
        }
    }
}

fn type_name(ty: &PapyrusType) -> Option<String> {
    match ty {
        PapyrusType::Object(n) | PapyrusType::Struct(n) => Some(n.clone()),
        _ => None,
    }
}

/// Zeroes the header identity fields and sorts every region the stock compiler emits in per-process `Hashtable`
/// order (string table, user flags, property and variable lists, per-state function lists, debug function list).
/// Everything else is deterministic and left intact.
pub fn canonicalize(p: &mut PexFilePayload) {
    p.compilation_time = 0;
    p.source_filename.clear();
    p.username.clear();
    p.machine_name.clear();
    p.string_table.sort();
    p.user_flags.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(d) = p.debug_info.as_mut() {
        d.modification_time = 0;
        d.functions.sort_by(|a, b| {
            (&a.object_name, &a.state_name, &a.function_name).cmp(&(
                &b.object_name,
                &b.state_name,
                &b.function_name,
            ))
        });
    }
    for o in &mut p.objects {
        o.variables.sort_by(|a, b| a.name.cmp(&b.name));
        o.properties.sort_by(|a, b| a.name.cmp(&b.name));
        // The struct member list permutes via the same randomized Hashtable (the debug `struct_orders` keeps source order).
        o.structs.sort_by(|a, b| a.name.cmp(&b.name));
        for s in &mut o.structs {
            s.members.sort_by(|a, b| a.name.cmp(&b.name));
        }
        // Stock orders the per-object state list via a randomized .NET Hashtable too. The empty-named default state sorts
        // to index 0.
        o.states.sort_by(|a, b| a.name.cmp(&b.name));
        for s in &mut o.states {
            s.functions.sort_by(|a, b| a.name.cmp(&b.name));
        }
    }
}

enum LocalEntry {
    Decl(PexLocalPayload),
    Block(Vec<PexLocalPayload>),
}

#[derive(Default)]
struct BlockFrame {
    temps: Vec<PexLocalPayload>,
    entries: Vec<LocalEntry>,
    /// Temps minted while this block is innermost, as (name, lowercased type), in allocation order (PCompiler
    /// `ptempVars`). Returned to the free-list when a statement in this block completes.
    ptemp: Vec<(String, String)>,
    /// Shadow-alias overrides this block installed, as (lowercased name, previous alias), replayed in reverse on exit.
    mangle_restores: Vec<(String, Option<String>)>,
}

impl BlockFrame {
    /// This block's temps first, then its declared locals and nested blocks in source order.
    fn flatten(self) -> Vec<PexLocalPayload> {
        let mut out = self.temps;
        for e in self.entries {
            match e {
                LocalEntry::Decl(l) => out.push(l),
                LocalEntry::Block(v) => out.extend(v),
            }
        }
        out
    }
}

#[derive(Default)]
struct Interner {
    order: Vec<String>,
    seen: HashSet<String>,
}

impl Interner {
    fn add(&mut self, s: &str) {
        if self.seen.insert(s.to_string()) {
            self.order.push(s.to_string());
        }
    }
}

/// Interns a function's content strings but not its name: state functions store one, property handlers do not.
fn intern_function_strings(it: &mut Interner, f: &PexFunctionPayload) {
    it.add(&f.return_type);
    it.add(&f.docstring);
    for p in &f.params {
        it.add(&p.name);
        it.add(&p.ty);
    }
    for l in &f.locals {
        it.add(&l.name);
        it.add(&l.ty);
    }
    for ins in &f.instructions {
        for a in &ins.args {
            if (a.value_type == VT_IDENT || a.value_type == VT_STRING) && a.data.is_string() {
                it.add(a.data.as_str().unwrap());
            }
        }
    }
}

fn ident(name: &str) -> PexValuePayload {
    PexValuePayload {
        value_type: VT_IDENT,
        data: serde_json::Value::String(name.to_string()),
    }
}

fn int_value(n: i64) -> PexValuePayload {
    PexValuePayload {
        value_type: VT_INT,
        data: serde_json::json!(n),
    }
}

fn default_local_value(ty: &PapyrusType) -> Option<PexValuePayload> {
    match ty {
        PapyrusType::Int => Some(int_value(0)),
        PapyrusType::Float => Some(PexValuePayload {
            value_type: VT_FLOAT,
            data: serde_json::json!(0.0),
        }),
        PapyrusType::Bool => Some(PexValuePayload {
            value_type: VT_BOOL,
            data: serde_json::json!(false),
        }),
        PapyrusType::String => Some(PexValuePayload {
            value_type: VT_STRING,
            data: serde_json::json!(""),
        }),
        _ => None,
    }
}

/// Evaluates a literal or negated numeric literal to its `.pex` value. A `= -1` default folds to a constant instead
/// of an INEG; non-constant expressions give None.
fn const_value(expr: &Expr) -> Option<PexValuePayload> {
    match expr {
        Expr::LiteralExpr { value, ty, .. } => Some(literal_value(value, ty)),
        Expr::UnaryExpr { op, operand, .. } if op == "-" => match operand.as_ref() {
            Expr::LiteralExpr {
                value: LiteralValue::Int(n),
                ..
            } => Some(int_value(-n)),
            Expr::LiteralExpr {
                value: LiteralValue::Float(f),
                ..
            } => Some(PexValuePayload {
                value_type: VT_FLOAT,
                data: serde_json::json!(-f),
            }),
            _ => None,
        },
        _ => None,
    }
}

fn is_comparison(op: &str) -> bool {
    matches!(op, "==" | "!=" | "<" | "<=" | ">" | ">=")
}

/// The type both comparison operands are promoted to. PapyrusCompiler (FO4 and Starfield) casts the right operand to
/// the left type when that is an implicit conversion, else the left to the right (`obj == false` compares as Bool,
/// `RefCollectionAlias == Alias` as Alias, `Int == Float` as Float).
fn common_compare_type(
    lt: &PapyrusType,
    rt: &PapyrusType,
    is_subtype: &impl Fn(&str, &str) -> bool,
) -> PapyrusType {
    if lt == rt || crate::typeck::is_implicitly_assignable(rt, lt, is_subtype) {
        return lt.clone();
    }
    if crate::typeck::is_implicitly_assignable(lt, rt, is_subtype) {
        return rt.clone();
    }
    lt.clone()
}

fn literal_value(value: &LiteralValue, ty: &str) -> PexValuePayload {
    match (value, ty) {
        (LiteralValue::Int(n), _) => PexValuePayload {
            value_type: VT_INT,
            data: serde_json::json!(n),
        },
        (LiteralValue::Float(f), _) => PexValuePayload {
            value_type: VT_FLOAT,
            data: serde_json::json!(f),
        },
        (LiteralValue::Str(s), _) => PexValuePayload {
            value_type: VT_STRING,
            data: serde_json::Value::String(s.clone()),
        },
        (LiteralValue::Bool(b), _) => PexValuePayload {
            value_type: VT_BOOL,
            data: serde_json::json!(b),
        },
        (LiteralValue::Null, _) => PexValuePayload {
            value_type: VT_NONE,
            data: serde_json::Value::Null,
        },
    }
}

fn has_flag(flags: &[String], name: &str) -> bool {
    flags.iter().any(|f| f.eq_ignore_ascii_case(name))
}

enum FnOrEvent<'a> {
    Fn(&'a FunctionDef),
    Event(&'a EventDef),
    /// A full property's Get (1) or Set (2) body.
    Accessor(&'a FunctionDef, &'a PropertyDef, u8),
}

impl FnOrEvent<'_> {
    fn line(&self) -> u32 {
        match self {
            FnOrEvent::Fn(f) | FnOrEvent::Accessor(f, ..) => f.pos.line,
            FnOrEvent::Event(e) => e.pos.line,
        }
    }
}

/// Merge a state's functions and events into source order (by declaration line)
/// so the script-global temp counter numbers them as the stock compiler does.
fn source_ordered<'a>(funcs: &'a [FunctionDef], events: &'a [EventDef]) -> Vec<FnOrEvent<'a>> {
    let mut items: Vec<FnOrEvent<'a>> = funcs
        .iter()
        .map(FnOrEvent::Fn)
        .chain(events.iter().map(FnOrEvent::Event))
        .collect();
    items.sort_by_key(FnOrEvent::line);
    items
}

/// FO4 mangles a remote/custom-event handler `Event Source.EventName(...)` into
/// a function named `::remote_Source_EventName`. Plain events keep their name.
fn remote_event_name(name: &str) -> String {
    if name.contains('.') {
        format!("::remote_{}", name.replace('.', "_"))
    } else {
        name.to_string()
    }
}

fn type_string_for_decl(ty: &str) -> String {
    let t = ty.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        "None".to_string()
    } else {
        parse_ty(t).to_string()
    }
}

/// Rewrites a type string to the stock casing: object type names are lowercased except the script's parent type,
/// which keeps its declared case. Primitives keep canonical case.
fn cased_type(ty: &str, parent: &str) -> String {
    if let Some(base) = ty.strip_suffix("[]") {
        return format!("{}[]", cased_type(base, parent));
    }
    match ty.to_ascii_lowercase().as_str() {
        "int" => "Int".to_string(),
        "float" => "Float".to_string(),
        "bool" => "Bool".to_string(),
        "string" => "String".to_string(),
        "var" => "Var".to_string(),
        "none" => "None".to_string(),
        // ScriptObject is the implicit root of every parent chain, so stock keeps its canonical case like a declared parent.
        "scriptobject" => "ScriptObject".to_string(),
        _ if !parent.is_empty() && ty.eq_ignore_ascii_case(parent) => parent.to_string(),
        _ => ty.to_ascii_lowercase(),
    }
}

/// Rewrites a struct type reference to the stock spelling `script#Struct`. Namespaced object types also contain `:` and
/// stay colon-separated unless proved to be structs.
fn qualify_struct(
    ty: &str,
    structs: &HashMap<String, String>,
    resolver: &SourceResolver,
) -> String {
    if let Some(base) = ty.strip_suffix("[]") {
        return format!("{}[]", qualify_struct(base, structs, resolver));
    }
    if let Some((owner, member)) = ty.rsplit_once(':') {
        if resolver.has_struct(owner, member) {
            return format!("{owner}#{member}");
        }
    }
    structs.get(ty).cloned().unwrap_or_else(|| ty.to_string())
}

fn rw_ty(
    ty: &str,
    parent: &str,
    structs: &HashMap<String, String>,
    resolver: &SourceResolver,
) -> String {
    qualify_struct(&cased_type(ty, parent), structs, resolver)
}

fn case_fn_types(
    f: &mut PexFunctionPayload,
    parent: &str,
    structs: &HashMap<String, String>,
    resolver: &SourceResolver,
) {
    f.return_type = rw_ty(&f.return_type, parent, structs, resolver);
    for p in &mut f.params {
        p.ty = rw_ty(&p.ty, parent, structs, resolver);
    }
    for l in &mut f.locals {
        l.ty = rw_ty(&l.ty, parent, structs, resolver);
    }
}

/// Applies the stock object-type lowercasing and struct qualification to every type string in the object.
/// `structs` maps the lowercased struct names the script can use to their stock spelling.
fn apply_type_name_case(
    obj: &mut PexObjectPayload,
    structs: &HashMap<String, String>,
    resolver: &SourceResolver,
) {
    let parent = obj.parent.clone();
    for v in &mut obj.variables {
        v.ty = rw_ty(&v.ty, &parent, structs, resolver);
    }
    for p in &mut obj.properties {
        p.ty = rw_ty(&p.ty, &parent, structs, resolver);
        if let Some(g) = p.getter.as_mut() {
            case_fn_types(g, &parent, structs, resolver);
        }
        if let Some(s) = p.setter.as_mut() {
            case_fn_types(s, &parent, structs, resolver);
        }
    }
    for st in &mut obj.states {
        for f in &mut st.functions {
            case_fn_types(f, &parent, structs, resolver);
        }
    }
}

/// `String` and the compile-time-only `CustomEventName` are the same runtime
/// type, so coercion between them emits no instruction.
fn is_string_like(ty: &PapyrusType) -> bool {
    matches!(ty, PapyrusType::String)
        || matches!(ty, PapyrusType::Object(n)
            if n.eq_ignore_ascii_case("customeventname") || n.eq_ignore_ascii_case("scripteventname"))
}

fn type_eq_ci(a: &PapyrusType, b: &PapyrusType) -> bool {
    match (a, b) {
        (PapyrusType::Object(x), PapyrusType::Object(y))
        // `Owner:Name`, `Owner#Name` and bare `Name` spell one struct type.
        | (PapyrusType::Struct(x), PapyrusType::Struct(y)) => crate::typeck::struct_qual_eq(x, y),
        (PapyrusType::Array(x), PapyrusType::Array(y)) => type_eq_ci(x, y),
        _ => a == b,
    }
}

/// Whether `cast_to` would emit a CAST instruction (mirrors its elision rules).
fn would_cast(from: &PapyrusType, to: &PapyrusType) -> bool {
    !type_eq_ci(from, to)
        && *to != PapyrusType::None
        && !(is_string_like(from) && is_string_like(to))
}

fn parse_ty(s: &str) -> PapyrusType {
    let s = s.trim();
    if let Some(elem) = s.strip_suffix("[]") {
        return PapyrusType::Array(Box::new(parse_ty(elem)));
    }
    match s.to_ascii_lowercase().as_str() {
        "int" => PapyrusType::Int,
        "float" => PapyrusType::Float,
        "bool" => PapyrusType::Bool,
        "string" => PapyrusType::String,
        "var" => PapyrusType::Var,
        "none" | "" => PapyrusType::None,
        _ => PapyrusType::Object(s.to_string()),
    }
}

fn arith_opcode(op: &str, result_ty: &PapyrusType) -> u8 {
    use PapyrusType::*;
    match (op, result_ty) {
        ("+", String) => OP_STRCAT,
        ("+", Float) => OP_FADD,
        ("+", _) => OP_IADD,
        ("-", Float) => OP_FSUB,
        ("-", _) => OP_ISUB,
        ("*", Float) => OP_FMUL,
        ("*", _) => OP_IMUL,
        ("/", Float) => OP_FDIV,
        ("/", _) => OP_IDIV,
        ("%", _) => OP_IMOD,
        _ => OP_IADD, // unreachable for the arithmetic operators above
    }
}

/// PapyrusCompiler (FO4 and Starfield) debug quirk: only a named state's first function is recorded under that
/// state; later ones go under the empty state, where a same-named entry keeps its slot but takes the later lines.
/// Entries are produced empty state first, then each state in source order.
fn stock_state_debug_entries(
    entries: Vec<PexDebugFunctionPayload>,
    work: &[(String, FnOrEvent)],
    state_names: &[String],
) -> Vec<PexDebugFunctionPayload> {
    let mut order: Vec<(usize, u32, PexDebugFunctionPayload)> = entries
        .into_iter()
        .zip(work)
        .map(|(dbg, (sname, it))| (state_names.iter().position(|s| s == sname).unwrap_or(0), it.line(), dbg))
        .collect();
    order.sort_by_key(|(state, line, _)| (*state, *line));
    let mut out: Vec<PexDebugFunctionPayload> = Vec::new();
    let mut named_seen: HashSet<usize> = HashSet::new();
    for (state, _, mut dbg) in order {
        if state != 0 && !named_seen.insert(state) {
            dbg.state_name.clear();
        }
        let same = out.iter_mut().find(|d| {
            d.state_name.eq_ignore_ascii_case(&dbg.state_name)
                && d.function_name.eq_ignore_ascii_case(&dbg.function_name)
                && d.function_type == dbg.function_type
        });
        match same {
            Some(existing) => *existing = dbg,
            None => out.push(dbg),
        }
    }
    out
}

/// Vararg guard operand list: count, then one identifier per guard.
fn guard_operands(guards: &[String]) -> Vec<PexValuePayload> {
    let mut args = vec![PexValuePayload {
        value_type: VT_INT,
        data: serde_json::json!(guards.len()),
    }];
    args.extend(guards.iter().map(|g| ident(g)));
    args
}

/// User-flag table for every FO4 `.pex`: the six flags of `Institute_Papyrus_Flags.flg` in one captured .NET
/// `Hashtable` order. The order differs between exe runs and the golden comparison sorts it. There is no `.flg`
/// parser.
fn default_user_flags(profile: GameProfile) -> Vec<PexUserFlagPayload> {
    if profile.game_id < 2 {
        return Vec::new();
    }
    [
        ("mandatory", 5u8),
        ("hidden", 0),
        ("default", 2),
        ("collapsedonref", 3),
        ("collapsedonbase", 4),
        ("conditional", 1),
    ]
    .into_iter()
    .map(|(name, index)| PexUserFlagPayload {
        name: name.to_string(),
        index,
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pex::PexFilePayload;
    use crate::profile::Game;

    fn compile_src(src: &str) -> PexFilePayload {
        compile_src_with_source_name(src, None)
    }

    fn compile_src_with_imports(src: &str, imports: &[String]) -> PexFilePayload {
        let parsed = crate::parser::parse_script(src);
        let script_docstring = parsed.script_docstring.clone();
        let property_groups = parsed.property_groups.clone();
        let ast = parsed.ast.expect("parse");
        let resolver = SourceResolver::with_self_ast(imports, &ast);
        let profile = GameProfile::for_game(Game::Fo4);
        let tc = crate::typeck::typeck(&ast, &resolver, profile);
        compile(
            &ast,
            &tc,
            &resolver,
            profile,
            None,
            &script_docstring,
            &property_groups,
            None,
        )
    }

    fn compile_src_with_source_name(src: &str, source_script_name: Option<&str>) -> PexFilePayload {
        let parsed = crate::parser::parse_script(src);
        let script_docstring = parsed.script_docstring.clone();
        let property_groups = parsed.property_groups.clone();
        let ast = parsed.ast.expect("parse");
        let resolver = SourceResolver::with_self_ast(&[], &ast);
        let profile = GameProfile::for_game(Game::Fo4);
        let tc = crate::typeck::typeck(&ast, &resolver, profile);
        compile(
            &ast,
            &tc,
            &resolver,
            profile,
            None,
            &script_docstring,
            &property_groups,
            source_script_name,
        )
    }

    /// Canonicalized copy for order-insensitive comparison.
    fn canon(p: &PexFilePayload) -> PexFilePayload {
        let mut p = p.clone();
        super::canonicalize(&mut p);
        p
    }

    #[test]
    fn codegen_matches_exe_goldens() {
        let goldens: &[(&str, &[u8])] = &[
            (
                "Scriptname GoldAdd\nInt Function F()\n  Return 1 + 2\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GoldAdd.pex"),
            ),
            (
                "Scriptname GRetLit\nInt Function F()\n  Return 5\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GRetLit.pex"),
            ),
            (
                "Scriptname GLocal\nInt Function F()\n  Int x = 5\n  Return x\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GLocal.pex"),
            ),
            (
                "Scriptname GLocalAdd\nInt Function F()\n  Int x = 1 + 2\n  Return x\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GLocalAdd.pex"),
            ),
            (
                "Scriptname GSub\nInt Function F()\n  Return 7 - 3\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GSub.pex"),
            ),
            (
                "Scriptname GMul\nInt Function F()\n  Return 2 * 3\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GMul.pex"),
            ),
            (
                "Scriptname GDiv\nInt Function F()\n  Return 8 / 2\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GDiv.pex"),
            ),
            (
                "Scriptname GMod\nInt Function F()\n  Return 9 % 4\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GMod.pex"),
            ),
            (
                "Scriptname GFloat\nFloat Function F()\n  Return 1.0 + 2.0\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GFloat.pex"),
            ),
            (
                "Scriptname GStr\nString Function F()\n  Return \"a\" + \"b\"\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GStr.pex"),
            ),
            (
                "Scriptname GVoid\nFunction F()\n  Return\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GVoid.pex"),
            ),
            (
                "Scriptname GEmpty\nFunction F()\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GEmpty.pex"),
            ),
            (
                "Scriptname GMix\nFloat Function F()\n  Return 1 + 2.0\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GMix.pex"),
            ),
            (
                "Scriptname GTwoLocal\nInt Function F()\n  Int x = 1 + 2\n  Int y = 3 + 4\n  Return x + y\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GTwoLocal.pex"),
            ),
            (
                "Scriptname GParam\nInt Function F(Int a, Int b)\n  Return a + b\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GParam.pex"),
            ),
            (
                "Scriptname GBool\nBool Function F()\n  Return True\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GBool.pex"),
            ),
            (
                "Scriptname GTwoFunc\nInt Function F()\n  Return 1 + 2\nEndFunction\nInt Function G()\n  Return 3 + 4\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GTwoFunc.pex"),
            ),
            (
                "Scriptname GLt\nBool Function F()\n  Return 2 < 3\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GLt.pex"),
            ),
            (
                "Scriptname GLe\nBool Function F()\n  Return 2 <= 3\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GLe.pex"),
            ),
            (
                "Scriptname GEq\nBool Function F()\n  Return 2 == 3\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GEq.pex"),
            ),
            (
                "Scriptname GNe\nBool Function F()\n  Return 2 != 3\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GNe.pex"),
            ),
            (
                "Scriptname GGt\nBool Function F()\n  Return 2 > 3\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GGt.pex"),
            ),
            (
                "Scriptname GGe\nBool Function F()\n  Return 2 >= 3\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GGe.pex"),
            ),
            (
                "Scriptname GNot\nBool Function F(Bool a)\n  Return !a\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GNot.pex"),
            ),
            (
                "Scriptname GNeg\nInt Function F(Int a)\n  Return -a\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GNeg.pex"),
            ),
            (
                "Scriptname GCast\nInt Function F(Float a)\n  Return a as Int\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GCast.pex"),
            ),
            (
                "Scriptname GIf\nInt Function F()\n  If 2 < 3\n    Return 1\n  EndIf\n  Return 0\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GIf.pex"),
            ),
            (
                "Scriptname GIfElse\nInt Function F()\n  If 2 < 3\n    Return 1\n  Else\n    Return 0\n  EndIf\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GIfElse.pex"),
            ),
            (
                "Scriptname GIfElseIf\nInt Function F(Int a)\n  If a == 1\n    Return 10\n  ElseIf a == 2\n    Return 20\n  Else\n    Return 0\n  EndIf\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GIfElseIf.pex"),
            ),
            (
                "Scriptname GWhile\nInt Function F()\n  Int x = 0\n  While x < 3\n    x = x + 1\n  EndWhile\n  Return x\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GWhile.pex"),
            ),
            (
                "Scriptname GAnd\nBool Function F(Bool a, Bool b)\n  Return a && b\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GAnd.pex"),
            ),
            (
                "Scriptname GOr\nBool Function F(Bool a, Bool b)\n  Return a || b\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GOr.pex"),
            ),
            (
                "Scriptname GArrLen\nInt Function F(Int[] a)\n  Return a.Length\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GArrLen.pex"),
            ),
            (
                "Scriptname GArrGet\nInt Function F(Int[] a)\n  Return a[0]\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GArrGet.pex"),
            ),
            (
                "Scriptname GArrSet\nFunction F(Int[] a)\n  a[0] = 5\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GArrSet.pex"),
            ),
            (
                "Scriptname GArrNew\nInt[] Function F()\n  Int[] a = new Int[4]\n  Return a\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GArrNew.pex"),
            ),
            (
                "Scriptname GArrFind\nInt Function F(Int[] a)\n  Return a.Find(7)\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GArrFind.pex"),
            ),
            (
                "Scriptname GArrMut\nFunction F(Int[] a)\n  a.Add(7)\n  a.Remove(0)\n  a.Clear()\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GArrMut.pex"),
            ),
            (
                "Scriptname GArrCast\nFunction F(Form[] a, Float[] b, Actor w, Int n)\n  a.Add(None)\n  a.Insert(w, n + 1)\n  Int x = a.Find(None, n + 1)\n  x = b.RFind(n)\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GArrCast.pex"),
            ),
            (
                "Scriptname GStruct\nStruct Point\n  Int X\n  Int Y\nEndStruct\nInt Function F()\n  Point p = new Point\n  p.X = 5\n  Return p.Y\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GStruct.pex"),
            ),
            (
                "Scriptname GPropHandler extends Quest\nInt _p\nInt Property P\n  Int Function Get()\n    Return _p\n  EndFunction\n  Function Set(Int v)\n    _p = v\n  EndFunction\nEndProperty\nInt Property RO = 3 AutoReadOnly\nFunction DoRead()\n  Int x = P\n  Int y = RO\nEndFunction\nFunction DoWrite()\n  P = 7\nEndFunction\nFunction DoCompound()\n  P += 1\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GPropHandler.pex"),
            ),
            (
                "Scriptname GSelfCall\nInt Function F()\n  Return G()\nEndFunction\nInt Function G()\n  Return 1\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GSelfCall.pex"),
            ),
            (
                "Scriptname GGlobalCall\nFunction F()\n  G()\nEndFunction\nFunction G() Global\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GGlobalCall.pex"),
            ),
            (
                "Scriptname GArgCall\nFunction F()\n  G(1, 2)\nEndFunction\nFunction G(Int a, Int b)\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GArgCall.pex"),
            ),
            (
                "Scriptname GDefArg\nFunction Caller()\n  Helper()\n  Helper(true)\n  Helper(abParam = true)\n  Multi(1, b = true)\nEndFunction\nFunction Helper(bool abParam = false)\nEndFunction\nFunction Multi(int a, bool b = false)\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GDefArg.pex"),
            ),
            (
                "Scriptname GPropGet\nInt Property P Auto\nInt Function F()\n  Return P\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GPropGet.pex"),
            ),
            (
                "Scriptname GPropSet\nInt Property P Auto\nFunction F()\n  P = 5\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GPropSet.pex"),
            ),
            (
                "Scriptname GEvent extends Quest\nEvent OnInit()\n  Int x = 1\nEndEvent\n",
                include_bytes!("../tests/codegen_golden/GEvent.pex"),
            ),
            (
                "Scriptname GEventArg extends ObjectReference\nEvent OnActivate(ObjectReference akActionRef)\nEndEvent\n",
                include_bytes!("../tests/codegen_golden/GEventArg.pex"),
            ),
            (
                "Scriptname GVarSet extends Quest\nInt _n\nFunction F()\n  _n = 5\nEndFunction\n",
                include_bytes!("../tests/codegen_golden/GVarSet.pex"),
            ),
            (
                "Scriptname GStates extends Quest\nInt Function F()\n  Return 1\nEndFunction\nState Running\n  Int Function F()\n    Return 2\n  EndFunction\nEndState\n",
                include_bytes!("../tests/codegen_golden/GStates.pex"),
            ),
            (
                "Scriptname GPropFull extends Quest\nInt _p\nInt Property P\n  Int Function Get()\n    Return _p\n  EndFunction\n  Function Set(Int v)\n    _p = v\n  EndFunction\nEndProperty\n",
                include_bytes!("../tests/codegen_golden/GPropFull.pex"),
            ),
            (
                "Scriptname GMulti extends Quest\nInt _alpha\nFloat _beta\nBool _gamma\nInt Property Pone Auto\nFloat Property Ptwo Auto\nBool Property Pthree Auto\nString Property Pfour Auto\n",
                include_bytes!("../tests/codegen_golden/GMulti.pex"),
            ),
        ];
        for (src, golden) in goldens {
            let theirs = crate::pex::parse_pex_bytes(golden).expect("parse golden");
            assert_eq!(
                canon(&compile_src(src)),
                canon(&theirs),
                "codegen diverges from the exe golden for {src:?}"
            );
        }
    }

    fn fn_named<'a>(p: &'a PexFilePayload, name: &str) -> &'a crate::pex::PexFunctionPayload {
        p.objects[0].states[0]
            .functions
            .iter()
            .find(|f| f.name == name)
            .unwrap()
    }

    fn opcodes(f: &crate::pex::PexFunctionPayload) -> Vec<u8> {
        f.instructions.iter().map(|i| i.opcode).collect()
    }

    fn compile_with_import_files(tag: &str, files: &[(&str, String)], src: &str) -> PexFilePayload {
        let import_dir = std::env::temp_dir().join(format!("{tag}{}", std::process::id()));
        for (rel, text) in files {
            let path = import_dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).expect("create import dir");
            std::fs::write(path, text).expect("write imported script");
        }
        let p = compile_src_with_imports(src, &[import_dir.to_string_lossy().into_owned()]);
        std::fs::remove_dir_all(&import_dir).expect("remove import dir");
        p
    }

    #[test]
    fn namespaced_script_calls_globals_statically() {
        let p = compile_with_import_files(
            "GNamespacedGlobals",
            &[
                ("ScriptObject.psc", "Scriptname ScriptObject Native Hidden\n".into()),
                ("Quest.psc", "Scriptname Quest Native Hidden\n".into()),
                ("Game.psc", "Scriptname Game Native Hidden\nBool Function IsPluginInstalled(String name) global native\n".into()),
                ("Debug.psc", "Scriptname Debug Native Hidden\nFunction Trace(String s, Int i = 0) global native\n".into()),
            ],
            "Scriptname B21:GRepro extends Quest\nFunction F()\n  If Game.IsPluginInstalled(\"EFF.esp\")\n    Debug.Trace(\"x\")\n  EndIf\nEndFunction\n",
        );
        let calls: Vec<_> = fn_named(&p, "F")
            .instructions
            .iter()
            .filter(|i| matches!(i.opcode, OP_CALLSTATIC | OP_CALLMETHOD))
            .map(|i| (i.opcode, i.args[0].clone()))
            .collect();
        assert_eq!(calls, vec![(OP_CALLSTATIC, ident("game")), (OP_CALLSTATIC, ident("debug"))]);
    }

    #[test]
    fn compound_assignments_read_and_write_the_same_target() {
        let p = compile_src(
            "Scriptname GCompoundLocal\nFunction F()\n  Int i = 1\n  Float f = 2.0\n  String s = \"x\"\n  i += 2\n  i -= 1\n  i *= 3\n  i /= 2\n  i %= 2\n  f += 1\n  s += 1\nEndFunction\n",
        );
        let f = fn_named(&p, "F");
        let arithmetic: Vec<u8> = opcodes(f)
            .into_iter()
            .filter(|op| {
                matches!(
                    *op,
                    OP_IADD | OP_ISUB | OP_IMUL | OP_IDIV | OP_IMOD | OP_FADD | OP_STRCAT
                )
            })
            .collect();
        assert_eq!(
            arithmetic,
            vec![OP_IADD, OP_ISUB, OP_IMUL, OP_IDIV, OP_IMOD, OP_FADD, OP_STRCAT]
        );
        assert_eq!(opcodes(f).iter().filter(|&&op| op == OP_ASSIGN).count(), 10);

        let p = compile_src(
            "Scriptname GCompoundArray\nFunction F(Int[] values, Int index)\n  values[index] += 2\nEndFunction\n",
        );
        assert_eq!(
            opcodes(fn_named(&p, "F")),
            vec![OP_ARRAYGETELEMENT, OP_IADD, OP_ASSIGN, OP_ARRAYSETELEMENT]
        );

        let p = compile_src(
            "Scriptname GCompoundStruct\nStruct Point\n  Int X\nEndStruct\nFunction F()\n  Point p = new Point\n  p.X += 2\nEndFunction\n",
        );
        assert_eq!(&opcodes(fn_named(&p, "F"))[2..], &[OP_STRUCTGET, OP_IADD, OP_ASSIGN, OP_STRUCTSET]);

        let p = compile_src(
            "Scriptname GHandlerCompound\nInt Property P\n  Int Function Get()\n    Return 5\n  EndFunction\n  Function Set(Int v)\n  EndFunction\nEndProperty\nFunction F()\n  P += 1\nEndFunction\n",
        );
        // Stock (PapyrusCompiler 2.8.0.4) allocates the PROPSET dest temp first but writes it last.
        let f = fn_named(&p, "F");
        assert_eq!(opcodes(f), vec![OP_PROPGET, OP_IADD, OP_ASSIGN, OP_PROPSET]);
        assert_eq!(f.instructions[0].args, vec![ident("P"), ident("self"), ident("::temp1")]);
        assert_eq!(
            f.instructions[1].args,
            vec![ident("::temp2"), ident("::temp1"), int_value(1)]
        );
        assert_eq!(f.instructions[2].args, vec![ident("::temp0"), ident("::temp2")]);
        assert_eq!(f.instructions[3].args, vec![ident("P"), ident("self"), ident("::temp0")]);
    }

    #[test]
    fn imported_script_members_dispatch_through_propget() {
        let box_ty = format!("GCompoundBox{}", std::process::id());
        let p = compile_with_import_files(
            "GCompoundBox",
            &[(
                &format!("{box_ty}.psc"),
                format!("Scriptname {box_ty}\nInt Property Count Auto\n"),
            )],
            &format!(
                "Scriptname GCompoundProperty\nFunction F({box_ty} box)\n  box.Count += 2\nEndFunction\n"
            ),
        );
        assert_eq!(opcodes(fn_named(&p, "F")), vec![OP_PROPGET, OP_IADD, OP_ASSIGN, OP_PROPSET]);

        let parent = format!("GInheritedParent{}", std::process::id());
        let p = compile_with_import_files(
            "GInheritedParent",
            &[(
                &format!("{parent}.psc"),
                format!("Scriptname {parent}\nInt Property StateIndex Auto\n"),
            )],
            &format!(
                "Scriptname GInheritedChild extends {parent}\nFunction F()\n  Int x = StateIndex\n  StateIndex = x + 1\nEndFunction\n"
            ),
        );
        let f = fn_named(&p, "F");
        assert!(opcodes(f).contains(&OP_PROPGET) && opcodes(f).contains(&OP_PROPSET));
        assert!(!f.instructions.iter().flat_map(|i| &i.args).any(|arg| {
            arg.value_type == VT_IDENT && arg.data.as_str() == Some("::StateIndex_var")
        }));

        let p = compile_with_import_files(
            "GForeignStruct",
            &[(
                "GForeignNs/Owner.psc",
                "Scriptname GForeignNs:Owner extends Quest\nStruct Pair\n  Int Regular = -1\nEndStruct\nPair[] Property Pairs Auto\n".to_string(),
            )],
            "Scriptname GForeignStructReader\nInt Function F(GForeignNs:Owner akOwner)\n  Return akOwner.Pairs[0].Regular\nEndFunction\n",
        );
        let ops = opcodes(fn_named(&p, "F"));
        assert!(ops.contains(&OP_STRUCTGET), "{ops:?}");
        assert_eq!(ops.iter().filter(|&&op| op == OP_PROPGET).count(), 1, "{ops:?}");
    }

    /// Bare names of a parent's struct, an imported one, and one another script knows through its own import.
    #[test]
    fn structs_of_parents_and_imports_match_the_exe_golden() {
        let ours = compile_with_import_files(
            "GStructUse",
            &[
                ("GStructHome.psc", "Scriptname GStructHome\nStruct Point\n  Int X\nEndStruct\n".into()),
                ("GStructSize.psc", "Scriptname GStructSize\nStruct Size\n  Float W\nEndStruct\n".into()),
                ("GStructImporter.psc", "Scriptname GStructImporter\nimport GStructHome\nPoint[] Property Path Auto\nPoint Function Mirror(Point p)\n  Return p\nEndFunction\n".into()),
            ],
            "Scriptname GStructUse extends GStructHome\nimport GStructSize\nSize held\nPoint Function F(GStructImporter o, Point[] all)\n  Point p = o.Mirror(None)\n  p.X = o.Path[0].X\n  held = new Size\n  held.W = p.X\n  all.Add(o.Mirror(p))\n  String label = \"w \" + held.W + o.Path[1].X\n  Return all[all.FindStruct(\"X\", 2)]\nEndFunction\n",
        );
        let theirs = crate::pex::parse_pex_bytes(include_bytes!("../tests/codegen_golden/GStructUse.pex")).expect("parse golden");
        assert_eq!(canon(&ours), canon(&theirs));
    }

    #[test]
    fn payload_names_keep_namespaces_and_source_hint() {
        let p = compile_src(
            "Scriptname GNamespacedType\nQuests:_Default:ProgressBar:MasterScript ProgressBar\n",
        );
        assert_eq!(
            p.objects[0].variables[0].ty,
            "quests:_default:progressbar:masterscript"
        );
        let p = compile_src_with_source_name(
            "Scriptname Foo:Bar\nFunction F()\nEndFunction\n",
            Some("foo:bar"),
        );
        assert_eq!(p.objects[0].name, "foo:bar");
        assert_eq!(
            p.debug_info.as_ref().unwrap().functions[0].object_name,
            "foo:bar"
        );
    }

    #[test]
    fn bare_primitive_locals_emit_default_assigns() {
        let p = compile_src(
            "Scriptname GLocalDefaults\nFunction F()\n  Int i\n  Float f\n  Bool b\n  String s\nEndFunction\n",
        );
        let f = fn_named(&p, "F");
        let value = |value_type, data| PexValuePayload { value_type, data };
        let expected = [
            vec![ident("i"), int_value(0)],
            vec![ident("f"), value(VT_FLOAT, serde_json::json!(0.0))],
            vec![ident("b"), value(VT_BOOL, serde_json::json!(false))],
            vec![ident("s"), value(VT_STRING, serde_json::json!(""))],
        ];
        for (instruction, args) in f.instructions.iter().zip(expected) {
            assert_eq!(instruction.opcode, OP_ASSIGN);
            assert_eq!(instruction.args, args);
        }
    }

    #[test]
    fn missing_namespaced_static_call_uses_expected_assignment_type() {
        let p = compile_src(
            "Scriptname GMissingStatic\nFunction F()\n  GlobalVariable g = Foo:Bar.GetGlobal()\nEndFunction\n",
        );
        let f = fn_named(&p, "F");
        assert_eq!(f.instructions.len(), 2);
        assert_eq!(f.instructions[0].opcode, OP_CALLSTATIC);
        assert_eq!(f.instructions[0].args[0], ident("foo:bar"));
        assert_eq!(f.instructions[0].args[2], ident("::temp0"));
        assert_eq!(f.instructions[1].opcode, OP_ASSIGN);
        assert_eq!(f.instructions[1].args, vec![ident("g"), ident("::temp0")]);
        assert!(!f.instructions.iter().any(|i| i.opcode == OP_CAST));
    }

    #[test]
    fn property_getters_and_local_shadowing() {
        let p = compile_src(
            "Scriptname GPropLit\nInt Property P\n  Int Function Get()\n    Return 5\n  EndFunction\nEndProperty\n",
        );
        let getter = p.objects[0].properties[0].getter.as_ref().unwrap();
        assert!(getter.locals.is_empty());
        assert_eq!(getter.instructions.len(), 1);
        assert_eq!(getter.instructions[0].opcode, OP_RETURN);
        assert_eq!(getter.instructions[0].args, vec![int_value(5)]);

        let p = compile_src("Scriptname GARO\nInt Property T = 3 AutoReadOnly\n");
        let prop = &p.objects[0].properties[0];
        assert_eq!(prop.flags, 1);
        assert!(prop.auto_var.is_empty());
        assert!(prop.setter.is_none());
        assert!(!p.objects[0].variables.iter().any(|v| v.name == "::T_var"));
        let getter = prop.getter.as_ref().unwrap();
        assert_eq!(getter.name, "get_T");
        assert_eq!(getter.instructions.len(), 1);
        assert_eq!(getter.instructions[0].args, vec![int_value(3)]);

        let p = compile_src(
            "Scriptname GShadow\nInt Property P\n  Int Function Get()\n    Return 5\n  EndFunction\nEndProperty\nFunction F()\n  Int P = 1\n  Int x = P\nEndFunction\n",
        );
        assert!(!opcodes(fn_named(&p, "F")).contains(&OP_PROPGET));
    }

    /// Stock's `DefaultDisableSelfTrigger.pex` passes an `objectReference` parameter into an
    /// `ObjectReference` slot with no CAST; member and local arguments behave the same.
    #[test]
    fn argument_type_casing_does_not_cast() {
        let p = compile_src(
            "Scriptname GCallTypeCase\nform Property F Auto\nFunction Caller()\n  Callee(F)\nEndFunction\nFunction Callee(Form akForm)\nEndFunction\n",
        );
        let f = fn_named(&p, "Caller");
        assert!(!opcodes(f).contains(&OP_CAST));
        assert_eq!(f.locals.len(), 1);
        assert_eq!(f.locals[0].name, "::nonevar");

        let p = compile_src(
            "Scriptname GCallLocalTypeCase\nFunction Caller(Actor akActor)\n  Callee(akActor)\nEndFunction\nFunction Callee(actor akActor)\nEndFunction\n",
        );
        assert!(!opcodes(fn_named(&p, "Caller")).contains(&OP_CAST));
    }

    /// Matches PapyrusCompiler 4.7.0.5's output for this source instruction for instruction: header
    /// 3.12 / game 4, a Return inside a lock unlocks first, TryLock writes a Bool temp.
    #[test]
    fn starfield_header_and_guard_lowering() {
        let src = "Scriptname SFGuards\nGuard G1 ProtectsFunctionLogic\nGuard G2 ProtectsFunctionLogic\nInt Function F()\n  LockGuard G1, G2\n    Return 1\n  EndLockGuard\n  TryLockGuard G1\n    Return 2\n  Else\n    Return 3\n  EndTryLockGuard\nEndFunction\n";
        let result = crate::compiler::compile_source(src, &[], Game::Starfield, None);
        let bytes = result.pex_bytes.expect("compiles");
        assert_eq!(bytes[..8], [0xDE, 0xC0, 0x57, 0xFA, 3, 12, 4, 0]);
        let p = crate::pex::parse_pex_bytes(&bytes).unwrap();
        assert_eq!(p.objects[0].guards, ["G1", "G2"]);
        let f = fn_named(&p, "F");
        assert_eq!(
            opcodes(f),
            [OP_LOCKGUARDS, OP_UNLOCKGUARDS, OP_RETURN, OP_UNLOCKGUARDS, OP_TRYLOCKGUARDS, OP_JMPF, OP_UNLOCKGUARDS, OP_RETURN, OP_UNLOCKGUARDS, OP_JMP, OP_RETURN]
        );
        let trylock = &f.instructions[4];
        let dest = trylock.args[0].data.as_str().unwrap();
        assert_eq!(f.locals.iter().find(|l| l.name == dest).unwrap().ty, "Bool");
    }

    #[test]
    fn starfield_rejects_self_only_calls_and_undeclared_events() {
        let src = "Scriptname SFSelfOnly\nFunction Lock() Protected SelfOnly\nEndFunction\nFunction F(SFSelfOnly other)\n  Lock()\n  Self.Lock()\n  other.Lock()\nEndFunction\n";
        let result = crate::compiler::compile_source(src, &[], Game::Starfield, None);
        let errors: Vec<_> = result.diagnostics.iter().map(|d| (d.line, d.message.as_str())).collect();
        assert_eq!(errors, [(7, "Cannot access self-only function Lock on another object")]);
        assert!(crate::compiler::compile_source(src, &[], Game::Fo4, None).ok);
    }

    #[test]
    fn slice_payload_matches_reference_and_round_trips() {
        let p = compile_src("ScriptName B21Slice extends Quest\n");
        assert_eq!((p.major_version, p.minor_version, p.game_id), (3, 9, 2));
        assert!(p.debug_info.is_none());
        assert_eq!(
            p.string_table,
            vec![
                "mandatory",
                "hidden",
                "default",
                "collapsedonref",
                "collapsedonbase",
                "conditional",
                "B21Slice",
                "Quest",
                "",
            ]
        );
        let o = &p.objects[0];
        assert_eq!((o.name.as_str(), o.parent.as_str()), ("B21Slice", "Quest"));
        assert_eq!(o.states.len(), 1);
        assert!(o.states[0].functions.is_empty());
        let bytes = crate::pex_writer::write_pex_bytes(&p).expect("write");
        assert_eq!(crate::pex::parse_pex_bytes(&bytes).expect("reparse"), p);
    }
}
