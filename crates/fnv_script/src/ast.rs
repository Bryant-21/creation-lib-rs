#[derive(Debug, Clone, PartialEq)]
pub struct Script {
    pub name: Option<String>,
    pub variables: Vec<VarDecl>,
    pub blocks: Vec<Block>,
    pub script_kind: ScriptKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptKind {
    Object,
    Quest,
    Effect,
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VarDecl {
    pub name: String,
    pub ty: VarType,
    pub initial: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarType {
    Int,
    Long,
    Short,
    Float,
    Ref,
    StringVar,
    /// xNVSE array_var: an `Int` handle into `Fusion:NVSE`'s array store.
    ArrayVar,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub event: String,
    pub args: Vec<Expr>,
    pub statements: Vec<Stmt>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    Set {
        target: LValue,
        value: Expr,
    },
    If {
        cond: Expr,
        then_branch: Vec<Stmt>,
        elif_branches: Vec<(Expr, Vec<Stmt>)>,
        else_branch: Vec<Stmt>,
    },
    Call(FunctionCall),
    Return,
    ScriptBlockEnd,
    While {
        cond: Expr,
        body: Vec<Stmt>,
    },
    ForEach {
        var: String,
        iterable: Expr,
        body: Vec<Stmt>,
    },
    Break,
    Continue,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Int(i64),
    Float(f64),
    String(String),
    Ident(String),
    Member {
        receiver: Box<Expr>,
        name: String,
    },
    BinOp {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    UnaryOp {
        op: UnaryOp,
        operand: Box<Expr>,
    },
    Call(FunctionCall),
    Index {
        base: Box<Expr>,
        key: Box<Expr>,
    },
    /// xNVSE slice key `low:high`, only valid as a subscript.
    Slice {
        low: Box<Expr>,
        high: Box<Expr>,
    },
    /// xNVSE `key::value`.
    Pair {
        key: Box<Expr>,
        value: Box<Expr>,
    },
    ArrayLit(Vec<Expr>),
    /// xNVSE `{k::v, ...}` map literal.
    MapLit(Vec<Expr>),
    /// xNVSE inline lambda `(begin Function {args} ... end)`: a `Function` block inside an expression.
    Lambda(Box<Block>),
    /// xNVSE arrow lambda `({params} => expr)`: params as a Function block's args (one `{...}` list).
    ArrowLambda { params: Vec<Expr>, body: Box<Expr> },
    /// xNVSE assignment used as a value: `While -1 < (iKey -= 1)`, `({} => Q.x = 1)`. Its value is the new value.
    Assign { target: Box<LValue>, value: Box<Expr> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Pow,
    BitAnd,
    BitOr,
    Shl,
    Shr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
    ToString,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FunctionCall {
    pub name: String,
    pub receiver: Option<Box<Expr>>,
    pub args: Vec<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LValue {
    Var(String),
    Member { receiver: Expr, name: String },
    Index { base: Expr, key: Expr },
}
