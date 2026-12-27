//! The compatibility checker: whether every document one JSON Schema accepts is read by another
//! ([`can_read`]), and whether a new document version keeps the policy of its type against the
//! recorded versions of its line ([`check_line`]).
//!
//! The checker compares the subset of JSON Schema the official libraries generate: `type` (a name
//! or a list), `properties`, `required`, `additionalProperties` (a boolean or a schema), `items`,
//! `enum`, `uniqueItems`, `contentEncoding`, and `anyOf`/`oneOf` (each branch; `anyOf [X, null]`
//! is the libraries' optional value). `title`, `description`, `$schema`, `format`, `default` and
//! `examples` are ignored. Any other keyword answers [`Outcome::CannotProve`], naming it: the
//! checker never calls compatible what it cannot compare.
//!
//! The properties an object writer may write beyond the ones it declares (its rest):
//!
//! - none, when its `additionalProperties` is `false`;
//! - the `additionalProperties` schema, when it is `true` or a schema (a map);
//! - none, when it says nothing about `additionalProperties` and declares at least one property:
//!   that is the libraries' shape for a struct or a class (`{"type":"object","properties":…,
//!   "required":…}`), and the libraries write only the declared fields;
//! - any property with any value otherwise: `true`, `{}` (the libraries' `JsonNode`, `Any`,
//!   `serde_json::Value`, `interface{}`), `{"type":"object"}` without properties.
//!
//! A property the writer requires without declaring it is written with the rest's schema, or with
//! any value when the rest is closed.
//!
//! A checked-in override schema is hand-written, so it is read as standard JSON Schema: an
//! override writer that declares properties and says nothing about `additionalProperties` may
//! write any other property ([`ReadOptions`], [`check_line_with`]).

use std::cell::Cell;
use std::fmt;
use std::rc::Rc;
use std::str::FromStr;

use serde_json::{Map, Value};

/// A compatibility policy, without its transitive flag ([`PolicySpec`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Policy {
    Backward,
    Forward,
    Full,
    None,
}

/// A type's policy as written in settings and on the wire: `BACKWARD`, `BACKWARD_TRANSITIVE`,
/// `FORWARD`, `FORWARD_TRANSITIVE`, `FULL`, `FULL_TRANSITIVE` or `NONE`. A transitive policy
/// compares a new version with every lower one of its line, the others with the highest lower one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PolicySpec {
    pub policy: Policy,
    pub transitive: bool,
}

/// A policy name that is not one of the seven.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsePolicyError(String);

impl fmt::Display for ParsePolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown compatibility policy {:?}: expected BACKWARD, BACKWARD_TRANSITIVE, FORWARD, \
             FORWARD_TRANSITIVE, FULL, FULL_TRANSITIVE or NONE",
            self.0
        )
    }
}

impl std::error::Error for ParsePolicyError {}

impl FromStr for PolicySpec {
    type Err = ParsePolicyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (name, transitive) = match s.strip_suffix("_TRANSITIVE") {
            Some(name) => (name, true),
            None => (s, false),
        };
        let policy = match name {
            "BACKWARD" => Policy::Backward,
            "FORWARD" => Policy::Forward,
            "FULL" => Policy::Full,
            // NONE compares nothing, so it has no transitive form.
            "NONE" if !transitive => Policy::None,
            _ => return Err(ParsePolicyError(s.to_owned())),
        };
        Ok(PolicySpec { policy, transitive })
    }
}

impl fmt::Display for PolicySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.policy {
            Policy::Backward => "BACKWARD",
            Policy::Forward => "FORWARD",
            Policy::Full => "FULL",
            Policy::None => return f.write_str("NONE"),
        };
        f.write_str(name)?;
        if self.transitive {
            f.write_str("_TRANSITIVE")?;
        }
        Ok(())
    }
}

/// Which side reads in one comparison: the new document reads what the old one accepted, or the
/// old one reads what the new one accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    NewReadsOld,
    OldReadsNew,
}

/// The document a version line holds: a command's or query's payload (read by the handler), its
/// response (read by the caller), or an event's payload (read by the consumers, like a payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Payload,
    Response,
    Event,
}

/// The answer of a comparison. The reasons are short and name the JSON path, for example
/// `/properties/total: required by the reader, absent from the writer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Compatible,
    Incompatible(Vec<String>),
    CannotProve(Vec<String>),
}

/// The comparisons a policy asks of a document of a role. The reader of a payload is the new
/// handler and the reader of a response is the old caller, so a response gets the reverse check
/// of a payload:
///
/// | policy | payload, event | response |
/// |---|---|---|
/// | `BACKWARD` | new reads old | old reads new |
/// | `FORWARD` | old reads new | new reads old |
/// | `FULL` | both | both |
/// | `NONE` | none | none |
pub fn directions(policy: Policy, role: Role) -> &'static [Direction] {
    use Direction::{NewReadsOld, OldReadsNew};
    let reversed = role == Role::Response;
    match (policy, reversed) {
        (Policy::Backward, false) | (Policy::Forward, true) => &[NewReadsOld],
        (Policy::Backward, true) | (Policy::Forward, false) => &[OldReadsNew],
        (Policy::Full, _) => &[NewReadsOld, OldReadsNew],
        (Policy::None, _) => &[],
    }
}

/// Checks a new document version against the recorded lower versions of its line, `older`
/// ordered oldest first: the last one only, or every one under a transitive policy. With two
/// directions (`FULL`) each reason starts with its direction (`new reads old: …`); against
/// several older versions, with the version's position in `older` (`older #1: …`, 1 the oldest).
pub fn check_line(policy: PolicySpec, role: Role, new: &Value, older: &[&Value]) -> Outcome {
    let new = Doc::generated(new);
    let older: Vec<Doc<'_>> = older.iter().map(|v| Doc::generated(v)).collect();
    check_line_with(policy, role, new, &older)
}

/// One document of a version line, and whether it is a checked-in override (hand-written, so
/// read as standard JSON Schema: an object without `additionalProperties` writes any property).
#[derive(Debug, Clone, Copy)]
pub struct Doc<'a> {
    pub schema: &'a Value,
    pub schema_override: bool,
}

impl<'a> Doc<'a> {
    /// A document the library generated from the message type.
    pub fn generated(schema: &'a Value) -> Doc<'a> {
        Doc {
            schema,
            schema_override: false,
        }
    }
}

/// How [`can_read_with`] reads the writer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadOptions {
    /// The writer is a checked-in override: an object that declares properties without
    /// `additionalProperties` may write any other property (standard JSON Schema), instead of
    /// only the declared ones (the libraries' generated shape).
    pub writer_is_override: bool,
}

/// The schema nodes one check of a document against its line may visit, every comparison of every
/// older version together. Two nested unions compare branch by branch, so a small document can ask
/// for a very long comparison: past this many visits the answer is [`Outcome::CannotProve`]
/// ([`TOO_COMPLEX`]), unless an incompatibility was already found.
pub const MAX_STEPS: usize = 1_000_000;

/// The reason of a comparison that ran out of [`MAX_STEPS`].
pub const TOO_COMPLEX: &str = "too complex to compare";

/// [`check_line`] over documents that may be checked-in overrides: in each comparison the writer's
/// [`Doc::schema_override`] decides how its undeclared properties are read ([`ReadOptions`]).
pub fn check_line_with(policy: PolicySpec, role: Role, new: Doc<'_>, older: &[Doc<'_>]) -> Outcome {
    check_line_within(policy, role, new, older, MAX_STEPS)
}

/// [`check_line_with`] within `steps` schema node visits.
pub fn check_line_within(
    policy: PolicySpec,
    role: Role,
    new: Doc<'_>,
    older: &[Doc<'_>],
    steps: usize,
) -> Outcome {
    let budget = Rc::new(Cell::new(steps));
    let dirs = directions(policy.policy, role);
    let targets: Vec<(usize, Doc<'_>)> = if policy.transitive {
        older.iter().copied().enumerate().collect()
    } else {
        older
            .iter()
            .copied()
            .enumerate()
            .next_back()
            .into_iter()
            .collect()
    };
    let mut acc = Acc::default();
    for &(index, old) in &targets {
        for &dir in dirs {
            let (reader, writer) = match dir {
                Direction::NewReadsOld => (new, old),
                Direction::OldReadsNew => (old, new),
            };
            let outcome = read_within(
                reader.schema,
                writer.schema,
                ReadOptions {
                    writer_is_override: writer.schema_override,
                },
                Rc::clone(&budget),
            );
            let mut prefix = String::new();
            if targets.len() > 1 {
                prefix.push_str(&format!("older #{}: ", index + 1));
            }
            if dirs.len() > 1 {
                prefix.push_str(match dir {
                    Direction::NewReadsOld => "new reads old: ",
                    Direction::OldReadsNew => "old reads new: ",
                });
            }
            let prefixed =
                |reasons: Vec<String>| reasons.into_iter().map(|r| format!("{prefix}{r}"));
            match outcome {
                Outcome::Compatible => {}
                Outcome::Incompatible(reasons) => acc.incompatible.extend(prefixed(reasons)),
                Outcome::CannotProve(reasons) => acc.unproven.extend(prefixed(reasons)),
            }
        }
    }
    acc.outcome()
}

/// Whether every document `written` accepts is accepted by `reader`.
pub fn can_read(reader: &Value, written: &Value) -> Outcome {
    can_read_with(reader, written, ReadOptions::default())
}

/// [`can_read`] with the writer read as `options` say.
pub fn can_read_with(reader: &Value, written: &Value, options: ReadOptions) -> Outcome {
    read_within(reader, written, options, Rc::new(Cell::new(MAX_STEPS)))
}

fn read_within(
    reader: &Value,
    written: &Value,
    options: ReadOptions,
    budget: Rc<Cell<usize>>,
) -> Outcome {
    let mut acc = Acc::with(options, budget);
    read(reader, written, "", &mut acc);
    acc.outcome()
}

/// The reasons found so far: a definite incompatibility wins over what could not be proved.
#[derive(Default)]
struct Acc {
    incompatible: Vec<String>,
    unproven: Vec<String>,
    /// The writer is a checked-in override: its missing `additionalProperties` means open.
    writer_override: bool,
    /// The node visits left, shared by every accumulator of one check.
    budget: Rc<Cell<usize>>,
}

impl Acc {
    fn with(options: ReadOptions, budget: Rc<Cell<usize>>) -> Acc {
        Acc {
            writer_override: options.writer_is_override,
            budget,
            ..Acc::default()
        }
    }

    /// An empty accumulator under the same options and budget.
    fn trial(&self) -> Acc {
        Acc {
            writer_override: self.writer_override,
            budget: Rc::clone(&self.budget),
            ..Acc::default()
        }
    }

    /// Takes one node visit; false (with the reason noted once) when none is left.
    fn step(&mut self) -> bool {
        match self.budget.get() {
            0 => {
                if !self.unproven.iter().any(|r| r == TOO_COMPLEX) {
                    self.unproven.push(TOO_COMPLEX.to_string());
                }
                false
            }
            n => {
                self.budget.set(n - 1);
                true
            }
        }
    }

    fn is_clean(&self) -> bool {
        self.incompatible.is_empty() && self.unproven.is_empty()
    }

    fn outcome(self) -> Outcome {
        if !self.incompatible.is_empty() {
            Outcome::Incompatible(dedup(self.incompatible))
        } else if !self.unproven.is_empty() {
            Outcome::CannotProve(dedup(self.unproven))
        } else {
            Outcome::Compatible
        }
    }

    fn refuse(&mut self, path: &str, why: impl fmt::Display) {
        self.incompatible.push(format!("{}: {why}", show(path)));
    }
}

fn dedup(reasons: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    reasons
        .into_iter()
        .filter(|r| seen.insert(r.clone()))
        .collect()
}

fn show(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

/// A JSON pointer segment (`~` and `/` escaped).
fn segment(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

static OPEN: Value = Value::Bool(true);

const IGNORED: &[&str] = &[
    "title",
    "description",
    "$schema",
    "format",
    "default",
    "examples",
];
const STRUCTURAL: &[&str] = &[
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "enum",
    "uniqueItems",
    "contentEncoding",
];
const UNIONS: &[&str] = &["anyOf", "oneOf"];

/// A schema as the checker sees it.
enum Shape<'a> {
    /// Accepts every document (`true`, or nothing but annotations).
    Any,
    /// Accepts no document (`false`).
    Never,
    /// `anyOf` or `oneOf` (`one`) branches.
    Union {
        branches: &'a [Value],
        one: bool,
    },
    Node(Node<'a>),
    /// Reasons it cannot be compared.
    Unsupported(Vec<String>),
}

fn classify<'a>(schema: &'a Value, path: &str) -> Shape<'a> {
    let map = match schema {
        Value::Bool(true) => return Shape::Any,
        Value::Bool(false) => return Shape::Never,
        Value::Object(map) => map,
        _ => {
            return Shape::Unsupported(vec![format!(
                "{}: a schema must be an object or a boolean",
                show(path)
            )]);
        }
    };
    let unknown: Vec<String> = map
        .keys()
        .filter(|k| {
            let k = k.as_str();
            !IGNORED.contains(&k) && !STRUCTURAL.contains(&k) && !UNIONS.contains(&k)
        })
        .map(|k| format!("{}: `{k}` is not supported", show(path)))
        .collect();
    if !unknown.is_empty() {
        return Shape::Unsupported(unknown);
    }
    let unions: Vec<&str> = UNIONS
        .iter()
        .copied()
        .filter(|k| map.contains_key(*k))
        .collect();
    if let Some(&keyword) = unions.first() {
        if unions.len() > 1 || STRUCTURAL.iter().any(|k| map.contains_key(*k)) {
            return Shape::Unsupported(vec![format!(
                "{}: `{keyword}` beside other keywords is not supported",
                show(path)
            )]);
        }
        return match map[keyword].as_array() {
            Some(branches) if !branches.is_empty() => Shape::Union {
                branches,
                one: keyword == "oneOf",
            },
            _ => Shape::Unsupported(vec![format!(
                "{}: `{keyword}` must be a non-empty list",
                show(path)
            )]),
        };
    }
    if !STRUCTURAL.iter().any(|k| map.contains_key(*k)) {
        return Shape::Any;
    }
    match Node::parse(map, path) {
        Ok(node) => Shape::Node(node),
        Err(reasons) => Shape::Unsupported(reasons),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Type {
    Null,
    Boolean,
    Integer,
    Number,
    String,
    Array,
    Object,
}

impl Type {
    /// Every document, by type: a number covers the integers.
    const EVERY: [Type; 6] = [
        Type::Null,
        Type::Boolean,
        Type::Number,
        Type::String,
        Type::Array,
        Type::Object,
    ];

    fn parse(name: &str) -> Option<Type> {
        Some(match name {
            "null" => Type::Null,
            "boolean" => Type::Boolean,
            "integer" => Type::Integer,
            "number" => Type::Number,
            "string" => Type::String,
            "array" => Type::Array,
            "object" => Type::Object,
            _ => return None,
        })
    }

    fn of(value: &Value) -> Type {
        match value {
            Value::Null => Type::Null,
            Value::Bool(_) => Type::Boolean,
            Value::Number(n) if n.is_i64() || n.is_u64() => Type::Integer,
            Value::Number(n) if n.as_f64().is_some_and(|f| f.fract() == 0.0) => Type::Integer,
            Value::Number(_) => Type::Number,
            Value::String(_) => Type::String,
            Value::Array(_) => Type::Array,
            Value::Object(_) => Type::Object,
        }
    }

    /// Whether a document of type `other` is a document of this type.
    fn covers(self, other: Type) -> bool {
        self == other || (self == Type::Number && other == Type::Integer)
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Type::Null => "null",
            Type::Boolean => "boolean",
            Type::Integer => "integer",
            Type::Number => "number",
            Type::String => "string",
            Type::Array => "array",
            Type::Object => "object",
        })
    }
}

/// A schema object of the supported keywords.
struct Node<'a> {
    types: Option<Vec<Type>>,
    values: Option<&'a [Value]>,
    properties: Option<&'a Map<String, Value>>,
    required: Vec<&'a str>,
    additional: Option<&'a Value>,
    items: Option<&'a Value>,
    unique: bool,
    encoding: Option<&'a str>,
}

impl<'a> Node<'a> {
    fn parse(map: &'a Map<String, Value>, path: &str) -> Result<Node<'a>, Vec<String>> {
        let mut errors = Vec::new();
        let mut malformed = |keyword: &str| {
            errors.push(format!("{}: `{keyword}` is malformed", show(path)));
        };
        let types = match map.get("type") {
            None => None,
            Some(Value::String(name)) => Type::parse(name).map(|t| vec![t]),
            Some(Value::Array(names)) => names
                .iter()
                .map(|n| n.as_str().and_then(Type::parse))
                .collect::<Option<Vec<_>>>(),
            Some(_) => None,
        };
        if map.contains_key("type") && types.is_none() {
            malformed("type");
        }
        let values = map.get("enum").and_then(Value::as_array).map(Vec::as_slice);
        if map.contains_key("enum") && values.is_none() {
            malformed("enum");
        }
        let properties = map.get("properties").and_then(Value::as_object);
        if map.contains_key("properties") && properties.is_none() {
            malformed("properties");
        }
        let required = match map.get("required") {
            None => Some(Vec::new()),
            Some(Value::Array(names)) => names.iter().map(Value::as_str).collect(),
            Some(_) => None,
        };
        if required.is_none() {
            malformed("required");
        }
        let additional = map.get("additionalProperties");
        if additional.is_some_and(|a| !a.is_boolean() && !a.is_object()) {
            malformed("additionalProperties");
        }
        let items = map.get("items");
        if items.is_some_and(|i| !i.is_boolean() && !i.is_object()) {
            malformed("items");
        }
        let unique = match map.get("uniqueItems") {
            None => Some(false),
            Some(v) => v.as_bool(),
        };
        if unique.is_none() {
            malformed("uniqueItems");
        }
        let encoding = map.get("contentEncoding").and_then(Value::as_str);
        if map.contains_key("contentEncoding") && encoding.is_none() {
            malformed("contentEncoding");
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(Node {
            types,
            values,
            properties,
            required: required.unwrap_or_default(),
            additional,
            items,
            unique: unique.unwrap_or_default(),
            encoding,
        })
    }

    /// A writer that is `true` or only annotations: any document, no declared property.
    fn any() -> Node<'static> {
        Node {
            types: None,
            values: None,
            properties: None,
            required: Vec::new(),
            additional: Some(&OPEN),
            items: None,
            unique: false,
            encoding: None,
        }
    }

    /// The types a writer writes (narrowed by its `enum`).
    fn written_types(&self) -> Vec<Type> {
        // An enum writes its values only: `{"type":"number","enum":[1,2]}` writes integers.
        let written: Vec<Type> = match self.values {
            Some(values) => values
                .iter()
                .map(Type::of)
                .filter(|&t| self.accepts(t))
                .collect(),
            None => self.types.clone().unwrap_or_else(|| Type::EVERY.to_vec()),
        };
        let mut types: Vec<Type> = Vec::new();
        for t in written {
            if !types.contains(&t) {
                types.push(t);
            }
        }
        types
    }

    /// The schema of the properties the writer may write beyond the declared ones (see the
    /// module docs), `None` when it writes none. A checked-in override (`hand_written`) is read
    /// as standard JSON Schema: no `additionalProperties` means any property.
    fn rest(&self, hand_written: bool) -> Option<&'a Value> {
        match self.additional {
            Some(Value::Bool(false)) => None,
            Some(rest) => Some(rest),
            None if !hand_written && self.properties.is_some_and(|p| !p.is_empty()) => None,
            None => Some(&OPEN),
        }
    }

    fn accepts(&self, t: Type) -> bool {
        self.types
            .as_ref()
            .is_none_or(|types| types.iter().any(|r| r.covers(t)))
    }

    fn property(&self, name: &str) -> Option<&'a Value> {
        self.properties.and_then(|p| p.get(name))
    }
}

fn read(reader: &Value, written: &Value, path: &str, acc: &mut Acc) {
    if !acc.step() {
        return;
    }
    let reader_shape = classify(reader, path);
    if matches!(reader_shape, Shape::Any) {
        return;
    }
    let writer = match classify(written, path) {
        Shape::Never => return,
        Shape::Unsupported(reasons) => {
            acc.unproven.extend(reasons);
            return;
        }
        // A writer of either branch: the reader reads each.
        Shape::Union { branches, .. } => {
            for branch in branches {
                read(reader, branch, path, acc);
            }
            return;
        }
        Shape::Any => Node::any(),
        Shape::Node(node) => node,
    };
    match reader_shape {
        Shape::Any => {}
        Shape::Unsupported(reasons) => acc.unproven.extend(reasons),
        Shape::Never => acc.refuse(path, "the reader accepts nothing"),
        Shape::Node(r) => {
            for t in writer.written_types() {
                read_typed(&r, &writer, t, path, acc);
            }
        }
        Shape::Union { branches, one } => read_union(branches, one, &writer, path, acc),
    }
}

/// The branches of a reader's union, nested unions flattened. A `oneOf` (at any level) is
/// flattened only when its branches are disjoint, where exactly one and at least one are the same;
/// otherwise it stays as one branch the checker cannot compare.
fn flatten<'a>(
    branches: &'a [Value],
    one: bool,
    path: &str,
    out: &mut Vec<Shape<'a>>,
    acc: &mut Acc,
) {
    let mut shapes = Vec::new();
    for branch in branches {
        if !acc.step() {
            return;
        }
        match classify(branch, path) {
            Shape::Union { branches, one } => flatten(branches, one, path, &mut shapes, acc),
            shape => shapes.push(shape),
        }
    }
    if one && shapes.len() > 1 && !disjoint(&shapes) {
        out.push(Shape::Unsupported(vec![format!(
            "{}: `oneOf` branches that may overlap are not supported",
            show(path)
        )]));
    } else {
        out.extend(shapes);
    }
}

fn read_union(branches: &[Value], one: bool, writer: &Node<'_>, path: &str, acc: &mut Acc) {
    let mut shapes = Vec::new();
    flatten(branches, one, path, &mut shapes, acc);
    if acc.budget.get() == 0 {
        acc.step();
        return;
    }
    for t in writer.written_types() {
        let mut unproven = None;
        let mut typed = Vec::new();
        let mut read_by_one = false;
        for shape in &shapes {
            if !acc.step() {
                return;
            }
            let mut trial = acc.trial();
            match shape {
                Shape::Any => {
                    read_by_one = true;
                    break;
                }
                Shape::Never => continue,
                Shape::Unsupported(reasons) => trial.unproven.extend(reasons.iter().cloned()),
                Shape::Node(r) if r.accepts(t) => {
                    read_typed(r, writer, t, path, &mut trial);
                    typed.push(trial.incompatible.clone());
                }
                Shape::Node(_) => continue,
                Shape::Union { .. } => unreachable!("flattened"),
            }
            if trial.is_clean() {
                read_by_one = true;
                break;
            }
            if trial.incompatible.is_empty() && unproven.is_none() {
                unproven = Some(trial.unproven);
            }
        }
        if read_by_one {
            continue;
        }
        match (unproven, typed.len()) {
            (Some(reasons), _) => acc.unproven.extend(reasons),
            (None, 1) => acc.incompatible.extend(typed.remove(0)),
            (None, _) => acc.refuse(path, format!("the reader does not accept {t}")),
        }
    }
}

/// Whether no document can match two of the branches (each branch has a type, none shared).
fn disjoint(shapes: &[Shape<'_>]) -> bool {
    let mut seen: Vec<Type> = Vec::new();
    for shape in shapes {
        let Shape::Node(node) = shape else {
            return false;
        };
        let Some(types) = node.types.as_ref() else {
            return false;
        };
        for &t in types {
            if seen.iter().any(|&s| s.covers(t) || t.covers(s)) {
                return false;
            }
        }
        seen.extend(types.iter().copied());
    }
    true
}

/// The reader `r` reads the documents of type `t` the writer `w` writes.
fn read_typed(r: &Node<'_>, w: &Node<'_>, t: Type, path: &str, acc: &mut Acc) {
    if !r.accepts(t) {
        acc.refuse(path, format!("the reader does not accept {t}"));
        return;
    }
    if let Some(allowed) = r.values {
        match w.values {
            None => acc.refuse(
                path,
                format!("the reader's enum limits the values, the writer's {t} is not limited"),
            ),
            Some(values) => {
                for value in values.iter().filter(|v| t.covers(Type::of(v))) {
                    if !allowed.contains(value) {
                        acc.refuse(path, format!("the reader's enum does not hold {value}"));
                    }
                }
            }
        }
    }
    match t {
        Type::String => {
            if let Some(expected) = r.encoding
                && w.encoding != Some(expected)
            {
                acc.refuse(
                    path,
                    format!(
                        "the reader expects contentEncoding {expected}, the writer gives {}",
                        w.encoding.unwrap_or("none")
                    ),
                );
            }
        }
        Type::Array => {
            if r.unique && !w.unique {
                acc.refuse(
                    path,
                    "the reader requires unique items, the writer does not",
                );
            }
            let items = format!("{path}/items");
            read(
                r.items.unwrap_or(&Value::Bool(true)),
                w.items.unwrap_or(&Value::Bool(true)),
                &items,
                acc,
            );
        }
        Type::Object => read_object(r, w, path, acc),
        Type::Null | Type::Boolean | Type::Integer | Type::Number => {}
    }
}

fn read_object(r: &Node<'_>, w: &Node<'_>, path: &str, acc: &mut Acc) {
    let at = |name: &str| format!("{path}/properties/{}", segment(name));
    for &name in &r.required {
        if w.required.contains(&name) {
            continue;
        }
        let why = if w.property(name).is_some() {
            "required by the reader, optional in the writer"
        } else {
            "required by the reader, absent from the writer"
        };
        acc.refuse(&at(name), why);
    }
    let reader_rest = r.additional.unwrap_or(&OPEN);
    let closed = matches!(reader_rest, Value::Bool(false));
    let writer_rest = w.rest(acc.writer_override);
    // What the reader makes of one property the writer writes.
    let take = |name: &str, written: &Value, acc: &mut Acc| match r.property(name) {
        Some(reader) => read(reader, written, &at(name), acc),
        None if closed => acc.refuse(&at(name), "written by the writer, refused by the reader"),
        None => read(reader_rest, written, &at(name), acc),
    };
    for (name, written) in w.properties.into_iter().flatten() {
        take(name, written, acc);
    }
    // Required without being declared: written with the rest's schema, or anything.
    for &name in &w.required {
        if w.property(name).is_none() {
            take(name, writer_rest.unwrap_or(&OPEN), acc);
        }
    }
    let Some(rest) = writer_rest else {
        return;
    };
    // Undeclared properties: the reader's known ones may come with the rest's values.
    for (name, reader) in r.properties.into_iter().flatten() {
        if w.property(name).is_none() && !w.required.contains(&name.as_str()) {
            read(reader, rest, &at(name), acc);
        }
    }
    let rest_path = format!("{path}/additionalProperties");
    if closed {
        acc.refuse(&rest_path, "written by the writer, refused by the reader");
    } else {
        read(reader_rest, rest, &rest_path, acc);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn spec(s: &str) -> PolicySpec {
        s.parse().unwrap()
    }

    fn reasons(outcome: &Outcome) -> &[String] {
        match outcome {
            Outcome::Compatible => &[],
            Outcome::Incompatible(r) | Outcome::CannotProve(r) => r,
        }
    }

    fn assert_incompatible(outcome: &Outcome, needle: &str) {
        assert!(
            matches!(outcome, Outcome::Incompatible(_)),
            "expected incompatible, got {outcome:?}"
        );
        assert!(
            reasons(outcome).iter().any(|r| r.contains(needle)),
            "no reason names {needle:?}: {outcome:?}"
        );
    }

    fn order(extra: Value, required: &[&str]) -> Value {
        let mut properties = json!({"id": {"type": "string"}});
        for (k, v) in extra.as_object().unwrap() {
            properties[k] = v.clone();
        }
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "orders.PlaceOrder",
            "type": "object",
            "properties": properties,
            "required": required,
        })
    }

    #[test]
    fn policies_parse_and_display() {
        for s in [
            "BACKWARD",
            "BACKWARD_TRANSITIVE",
            "FORWARD",
            "FORWARD_TRANSITIVE",
            "FULL",
            "FULL_TRANSITIVE",
            "NONE",
        ] {
            assert_eq!(spec(s).to_string(), s);
        }
        assert_eq!(
            spec("FULL_TRANSITIVE"),
            PolicySpec {
                policy: Policy::Full,
                transitive: true
            }
        );
        assert!("NONE_TRANSITIVE".parse::<PolicySpec>().is_err());
        assert!("backward".parse::<PolicySpec>().is_err());
        assert!("".parse::<PolicySpec>().is_err());
    }

    #[test]
    fn adding_an_optional_property_is_backward_compatible() {
        let old = order(json!({}), &["id"]);
        let new = order(
            json!({"note": {"anyOf": [{"type": "string"}, {"type": "null"}]}}),
            &["id"],
        );
        assert_eq!(
            check_line(spec("BACKWARD"), Role::Payload, &new, &[&old]),
            Outcome::Compatible
        );
        assert_eq!(
            check_line(spec("BACKWARD"), Role::Event, &new, &[&old]),
            Outcome::Compatible
        );
    }

    #[test]
    fn adding_a_required_property_is_not_backward_compatible() {
        let old = order(json!({}), &["id"]);
        let new = order(json!({"total": {"type": "number"}}), &["id", "total"]);
        let outcome = check_line(spec("BACKWARD"), Role::Payload, &new, &[&old]);
        assert_incompatible(
            &outcome,
            "/properties/total: required by the reader, absent from the writer",
        );
    }

    #[test]
    fn removing_a_property_is_forward_incompatible_when_additional_properties_false() {
        // The reader that refuses unknown properties is the one that lost `note`. Under FORWARD
        // that reader is the new one for a response (the old handler writes `note`, the new
        // caller reads it), and the old one for a payload (`note` required, never written again).
        let mut old = order(json!({"note": {"type": "string"}}), &["id", "note"]);
        let mut new = order(json!({}), &["id"]);
        old["additionalProperties"] = json!(false);
        new["additionalProperties"] = json!(false);

        let response = check_line(spec("FORWARD"), Role::Response, &new, &[&old]);
        assert_incompatible(
            &response,
            "/properties/note: written by the writer, refused by the reader",
        );
        let payload = check_line(spec("FORWARD"), Role::Payload, &new, &[&old]);
        assert_incompatible(
            &payload,
            "/properties/note: required by the reader, absent from the writer",
        );

        // An open reader ignores the property it no longer knows.
        let open = order(json!({}), &["id"]);
        assert_eq!(
            check_line(spec("FORWARD"), Role::Response, &open, &[&old]),
            Outcome::Compatible
        );
    }

    #[test]
    fn narrowing_a_type_is_incompatible() {
        let old = order(
            json!({"note": {"type": ["string", "null"]}}),
            &["id", "note"],
        );
        let new = order(json!({"note": {"type": "string"}}), &["id", "note"]);
        let outcome = check_line(spec("BACKWARD"), Role::Payload, &new, &[&old]);
        assert_incompatible(
            &outcome,
            "/properties/note: the reader does not accept null",
        );
        // Widening is the other way round.
        assert_eq!(
            check_line(spec("BACKWARD"), Role::Payload, &old, &[&new]),
            Outcome::Compatible
        );
        // The libraries' `Option` shape reads both.
        let option = order(
            json!({"note": {"anyOf": [{"type": "string"}, {"type": "null"}]}}),
            &["id"],
        );
        assert_eq!(can_read(&option, &old), Outcome::Compatible);
        assert_incompatible(
            &can_read(&old, &option),
            "/properties/note: required by the reader, optional in the writer",
        );
        // An integer is a number; a number is not an integer.
        assert_eq!(
            can_read(&json!({"type": "number"}), &json!({"type": "integer"})),
            Outcome::Compatible
        );
        assert_incompatible(
            &can_read(&json!({"type": "integer"}), &json!({"type": "number"})),
            "/: the reader does not accept number",
        );
    }

    #[test]
    fn unions_read_branch_by_branch() {
        let option = json!({"anyOf": [{"type": "string"}, {"type": "null"}]});
        assert_incompatible(
            &can_read(&option, &json!({"type": "integer"})),
            "/: the reader does not accept integer",
        );
        assert_eq!(
            can_read(&option, &json!({"type": "null"})),
            Outcome::Compatible
        );
        // A union writer: the reader reads every branch.
        assert_incompatible(
            &can_read(&json!({"type": "string"}), &option),
            "/: the reader does not accept null",
        );
        // oneOf with branches of distinct types is a union; overlapping ones cannot be proved.
        let one = json!({"oneOf": [{"type": "string"}, {"type": "integer"}]});
        assert_eq!(
            can_read(&one, &json!({"type": "integer"})),
            Outcome::Compatible
        );
        let overlap = json!({"oneOf": [{"type": "number"}, {"type": "integer"}]});
        assert!(matches!(
            can_read(&overlap, &json!({"type": "integer"})),
            Outcome::CannotProve(_)
        ));
        // The reason of the only branch that takes the type is kept.
        let objects = json!({"anyOf": [
            {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
            {"type": "null"},
        ]});
        assert_incompatible(
            &can_read(&objects, &json!({"type": "object"})),
            "/properties/a: required by the reader, absent from the writer",
        );
    }

    #[test]
    fn open_writers_write_undeclared_properties() {
        // `additionalProperties: true` writes any property: a closed reader refuses it.
        let closed = json!({"type": "object", "properties": {"x": {"type": "integer"}}, "additionalProperties": false});
        assert_incompatible(
            &can_read(
                &closed,
                &json!({"type": "object", "additionalProperties": true}),
            ),
            "/additionalProperties: written by the writer, refused by the reader",
        );
        // Required without being declared: any value, so not an integer for sure.
        let x =
            json!({"type": "object", "properties": {"x": {"type": "integer"}}, "required": ["x"]});
        assert_incompatible(
            &can_read(&x, &json!({"type": "object", "required": ["x"]})),
            "/properties/x: the reader does not accept string",
        );
        // `{}` (JsonNode, Any, serde_json::Value) writes anything, an object with any `a` included.
        let reader = order(
            json!({"meta": {"type": "object", "properties": {"a": {"type": "string"}}}}),
            &["id", "meta"],
        );
        let writer = order(json!({"meta": {}}), &["id", "meta"]);
        assert_incompatible(
            &can_read(&reader, &writer),
            "/properties/meta/properties/a: the reader does not accept",
        );
        assert_incompatible(
            &can_read(&reader, &order(json!({"meta": true}), &["id", "meta"])),
            "/properties/meta",
        );
        assert_incompatible(
            &can_read(
                &reader,
                &order(json!({"meta": {"type": "object"}}), &["id", "meta"]),
            ),
            "/properties/meta/properties/a",
        );
        // A library struct (declared properties, no additionalProperties) writes only those.
        let lib = order(
            json!({"meta": {"type": "object", "properties": {"b": {"type": "integer"}}}}),
            &["id", "meta"],
        );
        assert_eq!(can_read(&reader, &lib), Outcome::Compatible);
        // An open reader reads the open writer.
        assert_eq!(
            can_read(
                &json!({"type": "object"}),
                &json!({"type": "object", "required": ["x"]})
            ),
            Outcome::Compatible
        );
    }

    #[test]
    fn an_override_writer_without_additional_properties_is_open() {
        // A checked-in override is hand-written: standard JSON Schema, so declaring properties
        // without `additionalProperties` lets it write any other property.
        let closed = json!({"type": "object", "properties": {"id": {"type": "string"}}, "additionalProperties": false});
        let writer = json!({"type": "object", "properties": {"id": {"type": "string"}}});
        assert_eq!(can_read(&closed, &writer), Outcome::Compatible);
        let hand = ReadOptions {
            writer_is_override: true,
        };
        assert_incompatible(
            &can_read_with(&closed, &writer, hand),
            "/additionalProperties: written by the writer, refused by the reader",
        );
        // A reader property the override does not declare may come with any value.
        let reader = order(json!({"total": {"type": "number"}}), &["id"]);
        let old = order(json!({}), &["id"]);
        assert_eq!(can_read(&reader, &old), Outcome::Compatible);
        assert_incompatible(
            &can_read_with(&reader, &old, hand),
            "/properties/total: the reader does not accept",
        );
        // Nested objects of an override are open too.
        let nested_reader = order(
            json!({"meta": {"type": "object", "properties": {"a": {"type": "string"}}}}),
            &["id", "meta"],
        );
        let nested_writer = order(
            json!({"meta": {"type": "object", "properties": {"b": {"type": "integer"}}}}),
            &["id", "meta"],
        );
        assert_eq!(
            can_read(&nested_reader, &nested_writer),
            Outcome::Compatible
        );
        assert_incompatible(
            &can_read_with(&nested_reader, &nested_writer, hand),
            "/properties/meta/properties/a",
        );
    }

    #[test]
    fn check_line_with_reads_each_writer_by_its_own_flag() {
        let closed_new = json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"], "additionalProperties": false});
        let old =
            json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]});
        let backward = spec("BACKWARD");
        // Payload, BACKWARD: the new reads the old; the old one is the writer.
        let generated_old = Doc::generated(&old);
        let override_old = Doc {
            schema: &old,
            schema_override: true,
        };
        assert_eq!(
            check_line_with(
                backward,
                Role::Payload,
                Doc::generated(&closed_new),
                &[generated_old]
            ),
            Outcome::Compatible
        );
        assert_eq!(
            check_line(backward, Role::Payload, &closed_new, &[&old]),
            Outcome::Compatible,
            "check_line reads generated documents"
        );
        assert_incompatible(
            &check_line_with(
                backward,
                Role::Payload,
                Doc::generated(&closed_new),
                &[override_old],
            ),
            "written by the writer, refused by the reader",
        );
        // The new document's flag does not matter when it is the reader.
        let override_new = Doc {
            schema: &closed_new,
            schema_override: true,
        };
        assert_eq!(
            check_line_with(backward, Role::Payload, override_new, &[generated_old]),
            Outcome::Compatible
        );
        // Response, BACKWARD: the old reads the new, so the new one's flag decides.
        let open_new = Doc {
            schema: &old,
            schema_override: true,
        };
        assert_incompatible(
            &check_line_with(
                backward,
                Role::Response,
                open_new,
                &[Doc::generated(&closed_new)],
            ),
            "written by the writer, refused by the reader",
        );
    }

    #[test]
    fn a_nested_one_of_keeps_exactly_one() {
        let reader = json!({"anyOf": [
            {"oneOf": [{"type": "number"}, {"type": "integer"}]},
            {"type": "string"},
        ]});
        let outcome = can_read(&reader, &json!({"type": "integer"}));
        assert!(matches!(outcome, Outcome::CannotProve(_)), "{outcome:?}");
        assert!(
            reasons(&outcome).iter().any(|r| r.contains("`oneOf`")),
            "{outcome:?}"
        );
        // The string branch still reads strings.
        assert_eq!(
            can_read(&reader, &json!({"type": "string"})),
            Outcome::Compatible
        );
        // A disjoint nested oneOf is a plain union.
        let disjoint = json!({"anyOf": [
            {"oneOf": [{"type": "boolean"}, {"type": "integer"}]},
            {"type": "null"},
        ]});
        assert_eq!(
            can_read(&disjoint, &json!({"type": "integer"})),
            Outcome::Compatible
        );
    }

    #[test]
    fn an_integer_enum_writes_integers() {
        let writer = json!({"type": "number", "enum": [1, 2]});
        assert_eq!(
            can_read(&json!({"type": "integer"}), &writer),
            Outcome::Compatible
        );
        assert_incompatible(
            &can_read(
                &json!({"type": "integer"}),
                &json!({"type": "number", "enum": [1, 2.5]}),
            ),
            "/: the reader does not accept number",
        );
        // An enum value the writer's type refuses is never written.
        assert_eq!(
            can_read(
                &json!({"type": "string"}),
                &json!({"type": "string", "enum": ["a", 1]})
            ),
            Outcome::Compatible
        );
    }

    /// (reader, writer, compatible?): an incompatible pair must never answer Compatible.
    #[test]
    fn soundness_table() {
        let obj = |props: Value, required: Value, extra: Value| {
            let mut s = json!({"type": "object", "properties": props, "required": required});
            for (k, v) in extra.as_object().unwrap() {
                s[k] = v.clone();
            }
            s
        };
        let none = json!({});
        let closed = json!({"additionalProperties": false});
        let s = json!({"type": "string"});
        let i = json!({"type": "integer"});
        let n = json!({"type": "number"});
        let null = json!({"type": "null"});
        let opt = |x: &Value| json!({"anyOf": [x, {"type": "null"}]});
        let arr = |x: &Value| json!({"type": "array", "items": x});
        let en = |v: Value| json!({"type": "string", "enum": v});
        let cases: Vec<(&str, Value, Value, bool)> = vec![
            // Objects, open and closed.
            (
                "same struct",
                obj(json!({"a": s}), json!(["a"]), none.clone()),
                obj(json!({"a": s}), json!(["a"]), none.clone()),
                true,
            ),
            (
                "open reader ignores extra",
                obj(json!({"a": s}), json!(["a"]), none.clone()),
                obj(json!({"a": s, "b": i}), json!(["a"]), none.clone()),
                true,
            ),
            (
                "closed reader refuses extra",
                obj(json!({"a": s}), json!(["a"]), closed.clone()),
                obj(json!({"a": s, "b": i}), json!(["a"]), none.clone()),
                false,
            ),
            (
                "closed reader, closed writer",
                obj(json!({"a": s, "b": i}), json!([]), closed.clone()),
                obj(json!({"a": s}), json!(["a"]), closed.clone()),
                true,
            ),
            (
                "closed reader, map writer",
                obj(json!({}), json!([]), closed.clone()),
                json!({"type": "object", "additionalProperties": s}),
                false,
            ),
            (
                "closed reader, true writer",
                obj(json!({}), json!([]), closed.clone()),
                json!(true),
                false,
            ),
            (
                "closed reader, {} writer",
                obj(json!({}), json!([]), closed.clone()),
                json!({}),
                false,
            ),
            (
                "closed reader, bare object writer",
                obj(json!({}), json!([]), closed.clone()),
                json!({"type": "object"}),
                false,
            ),
            (
                "required vs optional",
                obj(json!({"a": s}), json!(["a"]), none.clone()),
                obj(json!({"a": s}), json!([]), none.clone()),
                false,
            ),
            (
                "required vs absent",
                obj(json!({"a": s}), json!(["a"]), none.clone()),
                obj(json!({}), json!([]), none.clone()),
                false,
            ),
            (
                "required undeclared",
                obj(json!({"a": i}), json!(["a"]), none.clone()),
                json!({"type": "object", "required": ["a"]}),
                false,
            ),
            (
                "required undeclared, map of int",
                obj(json!({"a": i}), json!(["a"]), none.clone()),
                json!({"type": "object", "required": ["a"], "additionalProperties": i}),
                true,
            ),
            (
                "map of int, reader props string",
                obj(json!({"a": s}), json!([]), none.clone()),
                json!({"type": "object", "additionalProperties": i}),
                false,
            ),
            (
                "maps widen",
                json!({"type": "object", "additionalProperties": n}),
                json!({"type": "object", "additionalProperties": i}),
                true,
            ),
            (
                "maps narrow",
                json!({"type": "object", "additionalProperties": i}),
                json!({"type": "object", "additionalProperties": n}),
                false,
            ),
            (
                "any value as object",
                json!({"type": "object"}),
                json!({}),
                false,
            ),
            // Nullable.
            ("option reads value", opt(&s), s.clone(), true),
            ("option reads null", opt(&s), null.clone(), true),
            ("value reads option", s.clone(), opt(&s), false),
            (
                "type list narrows",
                s.clone(),
                json!({"type": ["string", "null"]}),
                false,
            ),
            (
                "type list widens",
                json!({"type": ["string", "null"]}),
                s.clone(),
                true,
            ),
            ("option of other", opt(&s), i.clone(), false),
            // Enums.
            (
                "enum widens",
                en(json!(["a", "b", "c"])),
                en(json!(["a", "b"])),
                true,
            ),
            (
                "enum narrows",
                en(json!(["a"])),
                en(json!(["a", "b"])),
                false,
            ),
            ("enum reads free string", en(json!(["a"])), s.clone(), false),
            ("string reads enum", s.clone(), en(json!(["a"])), true),
            // Numbers.
            ("number reads integer", n.clone(), i.clone(), true),
            ("integer reads number", i.clone(), n.clone(), false),
            ("string reads integer", s.clone(), i.clone(), false),
            // Arrays.
            ("items widen", arr(&n), arr(&i), true),
            ("items narrow", arr(&i), arr(&n), false),
            ("items any", arr(&i), json!({"type": "array"}), false),
            ("items of nullable", arr(&s), arr(&opt(&s)), false),
            (
                "unique required",
                json!({"type": "array", "items": s, "uniqueItems": true}),
                arr(&s),
                false,
            ),
            (
                "unique given",
                arr(&s),
                json!({"type": "array", "items": s, "uniqueItems": true}),
                true,
            ),
            (
                "bytes vs string",
                json!({"type": "string", "contentEncoding": "base64"}),
                s.clone(),
                false,
            ),
            // Unions.
            (
                "anyOf reader reads each",
                json!({"anyOf": [s, i]}),
                i.clone(),
                true,
            ),
            (
                "anyOf reader misses",
                json!({"anyOf": [s, i]}),
                json!({"type": "boolean"}),
                false,
            ),
            (
                "anyOf writer, reader one",
                s.clone(),
                json!({"anyOf": [s, i]}),
                false,
            ),
            (
                "anyOf both ways",
                json!({"anyOf": [i, s]}),
                json!({"anyOf": [s, i]}),
                true,
            ),
            (
                "oneOf disjoint reads",
                json!({"oneOf": [s, i]}),
                i.clone(),
                true,
            ),
            ("oneOf writer", s.clone(), json!({"oneOf": [s, i]}), false),
            ("oneOf overlap", json!({"oneOf": [n, i]}), i.clone(), false),
            (
                "anyOf of objects",
                json!({"anyOf": [obj(json!({"a": s}), json!(["a"]), none.clone()), null]}),
                obj(json!({"a": i}), json!(["a"]), none.clone()),
                false,
            ),
            (
                "anyOf of objects ok",
                json!({"anyOf": [obj(json!({"a": n}), json!(["a"]), none.clone()), null]}),
                obj(json!({"a": i}), json!(["a"]), none.clone()),
                true,
            ),
            // Top level.
            ("false reader", json!(false), s.clone(), false),
            ("true reader", json!(true), json!({"allOf": []}), true),
        ];
        for (name, reader, writer, compatible) in cases {
            let outcome = can_read(&reader, &writer);
            if compatible {
                assert_eq!(outcome, Outcome::Compatible, "{name}");
            } else {
                assert_ne!(
                    outcome,
                    Outcome::Compatible,
                    "{name}: {reader} reading {writer}"
                );
            }
        }
    }

    #[test]
    fn enum_removal_breaks_readers() {
        let status = |values: Value| {
            order(
                json!({"status": {"type": "string", "enum": values}}),
                &["id", "status"],
            )
        };
        let old = status(json!(["open", "paid", "shipped"]));
        let new = status(json!(["open", "paid"]));
        let outcome = check_line(spec("BACKWARD"), Role::Payload, &new, &[&old]);
        assert_incompatible(
            &outcome,
            "/properties/status: the reader's enum does not hold \"shipped\"",
        );
        // The old reader still reads the smaller set.
        assert_eq!(
            check_line(spec("FORWARD"), Role::Payload, &new, &[&old]),
            Outcome::Compatible
        );
        // A plain string is not limited to the enum.
        let free = order(json!({"status": {"type": "string"}}), &["id", "status"]);
        assert_incompatible(&can_read(&new, &free), "/properties/status");
        assert_eq!(can_read(&free, &new), Outcome::Compatible);
    }

    #[test]
    fn nested_objects_and_array_items_are_walked() {
        let doc = |line_required: Value, email: bool| {
            let mut customer = json!({
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"],
            });
            if email {
                customer["properties"]["email"] = json!({"type": "string"});
                customer["required"] = json!(["name", "email"]);
            }
            order(
                json!({
                    "customer": customer,
                    "lines": {"type": "array", "items": {
                        "type": "object",
                        "properties": {"sku": {"type": "string"}, "qty": {"type": "integer"}},
                        "required": line_required,
                    }},
                }),
                &["id", "customer", "lines"],
            )
        };
        let old = doc(json!(["sku"]), false);
        let new = doc(json!(["sku", "qty"]), true);
        let outcome = check_line(spec("BACKWARD"), Role::Payload, &new, &[&old]);
        assert_incompatible(
            &outcome,
            "/properties/lines/items/properties/qty: required by the reader, optional in the writer",
        );
        assert_incompatible(
            &outcome,
            "/properties/customer/properties/email: required by the reader, absent from the writer",
        );
        assert_eq!(reasons(&outcome).len(), 2, "{outcome:?}");

        // Maps: the values are walked too.
        let map = |value: &str| json!({"type": "object", "additionalProperties": {"type": value}});
        assert_eq!(
            can_read(&map("number"), &map("integer")),
            Outcome::Compatible
        );
        assert_incompatible(
            &can_read(&map("integer"), &map("string")),
            "/additionalProperties",
        );
    }

    #[test]
    fn response_role_reverses_direction() {
        let old = order(json!({"total": {"type": "number"}}), &["id", "total"]);
        let added = order(
            json!({"total": {"type": "number"}, "currency": {"type": "string"}}),
            &["id", "total", "currency"],
        );
        let removed = order(json!({}), &["id"]);
        // A response gains a required property: the old caller reads it without knowing it.
        assert_eq!(
            check_line(spec("BACKWARD"), Role::Response, &added, &[&old]),
            Outcome::Compatible
        );
        assert!(matches!(
            check_line(spec("BACKWARD"), Role::Payload, &added, &[&old]),
            Outcome::Incompatible(_)
        ));
        // A response loses a property the old caller requires.
        assert_incompatible(
            &check_line(spec("BACKWARD"), Role::Response, &removed, &[&old]),
            "/properties/total: required by the reader, absent from the writer",
        );
        assert_eq!(
            check_line(spec("BACKWARD"), Role::Payload, &removed, &[&old]),
            Outcome::Compatible
        );
        // FORWARD swaps both.
        assert!(matches!(
            check_line(spec("FORWARD"), Role::Response, &added, &[&old]),
            Outcome::Incompatible(_)
        ));
        assert_eq!(
            check_line(spec("FORWARD"), Role::Response, &removed, &[&old]),
            Outcome::Compatible
        );
        assert_eq!(
            directions(Policy::Backward, Role::Payload),
            &[Direction::NewReadsOld]
        );
        assert_eq!(
            directions(Policy::Backward, Role::Event),
            &[Direction::NewReadsOld]
        );
        assert_eq!(
            directions(Policy::Backward, Role::Response),
            &[Direction::OldReadsNew]
        );
        assert_eq!(
            directions(Policy::Forward, Role::Payload),
            &[Direction::OldReadsNew]
        );
        assert_eq!(
            directions(Policy::Forward, Role::Response),
            &[Direction::NewReadsOld]
        );
        assert_eq!(directions(Policy::None, Role::Payload), &[] as &[Direction]);
    }

    #[test]
    fn full_checks_both_ways() {
        let old = order(
            json!({"status": {"type": "string", "enum": ["open", "paid"]}}),
            &["id"],
        );
        let optional = order(
            json!({"status": {"type": "string", "enum": ["open", "paid"]}, "note": {"type": "string"}}),
            &["id"],
        );
        let required = order(
            json!({"status": {"type": "string", "enum": ["open", "paid"]}, "total": {"type": "number"}}),
            &["id", "total"],
        );
        let more = order(
            json!({"status": {"type": "string", "enum": ["open", "paid", "void"]}}),
            &["id"],
        );
        let full = spec("FULL");
        assert_eq!(
            check_line(full, Role::Payload, &optional, &[&old]),
            Outcome::Compatible
        );
        // Backward fails: the new reader requires `total`.
        assert_incompatible(
            &check_line(full, Role::Payload, &required, &[&old]),
            "new reads old: /properties/total",
        );
        // Forward fails: the old reader does not know `void`.
        assert_eq!(
            check_line(spec("BACKWARD"), Role::Payload, &more, &[&old]),
            Outcome::Compatible
        );
        assert_incompatible(
            &check_line(full, Role::Payload, &more, &[&old]),
            "old reads new: /properties/status",
        );
        assert_incompatible(
            &check_line(full, Role::Response, &more, &[&old]),
            "\"void\"",
        );
        assert_eq!(directions(Policy::Full, Role::Response).len(), 2);
    }

    #[test]
    fn none_is_always_compatible() {
        let old = order(json!({"total": {"type": "number"}}), &["id", "total"]);
        let new = json!({"type": "string", "allOf": [{"$ref": "#/x"}]});
        for role in [Role::Payload, Role::Response, Role::Event] {
            assert_eq!(
                check_line(spec("NONE"), role, &new, &[&old]),
                Outcome::Compatible
            );
        }
    }

    #[test]
    fn transitive_checks_every_older_version() {
        let v1 = order(json!({"kind": {"type": "integer"}}), &["id", "kind"]);
        let v2 = order(json!({}), &["id"]);
        let v3 = order(json!({"kind": {"type": "string"}}), &["id"]);
        // The highest lower version only: v2 writes no `kind`.
        assert_eq!(
            check_line(spec("BACKWARD"), Role::Payload, &v3, &[&v1, &v2]),
            Outcome::Compatible
        );
        // Every lower one: v1 wrote `kind` as an integer.
        assert_incompatible(
            &check_line(spec("BACKWARD_TRANSITIVE"), Role::Payload, &v3, &[&v1, &v2]),
            "/properties/kind: the reader does not accept integer",
        );
        assert_eq!(
            check_line(spec("BACKWARD_TRANSITIVE"), Role::Payload, &v3, &[]),
            Outcome::Compatible
        );
    }

    #[test]
    fn unsupported_keywords_cannot_prove() {
        let plain = order(json!({}), &["id"]);
        let cases = [
            ("$ref", json!({"$ref": "#/$defs/Order"})),
            ("allOf", json!({"allOf": [{"type": "object"}]})),
            (
                "patternProperties",
                json!({"type": "object", "patternProperties": {"^x-": {"type": "string"}}}),
            ),
            (
                "if",
                json!({"type": "object", "if": {"required": ["id"]}, "then": {}}),
            ),
        ];
        for (keyword, schema) in cases {
            for outcome in [
                can_read(&schema, &plain),
                can_read(&plain, &schema),
                check_line(spec("FULL"), Role::Payload, &schema, &[&plain]),
                can_read(
                    &order(json!({"inner": schema.clone()}), &["id", "inner"]),
                    &order(json!({"inner": schema.clone()}), &["id", "inner"]),
                ),
            ] {
                assert!(
                    matches!(outcome, Outcome::CannotProve(_)),
                    "{keyword}: {outcome:?}"
                );
                assert!(
                    reasons(&outcome)
                        .iter()
                        .any(|r| r.contains(&format!("`{keyword}`"))),
                    "{keyword}: {outcome:?}"
                );
            }
        }
        // A reader that accepts anything needs no proof about the writer.
        assert_eq!(
            can_read(&json!({}), &json!({"$ref": "#/x"})),
            Outcome::Compatible
        );
        assert_eq!(
            can_read(&json!(true), &json!({"allOf": []})),
            Outcome::Compatible
        );
    }

    /// Nested unions `width` wide and `levels` deep: as a reader, every branch but the last
    /// refuses an object (a required `z` the writer never writes) only after reading its whole
    /// subtree, so reading a writer nest of the same shape costs (width²)^levels visits.
    pub(crate) fn union_nest(width: usize, levels: usize, reader: bool) -> Value {
        let mut s = json!(true);
        for _ in 0..levels {
            let branches: Vec<Value> = (0..width)
                .map(|i| {
                    if reader && i + 1 < width {
                        json!({"properties": {"a": s.clone()}, "required": ["z"]})
                    } else {
                        json!({"properties": {"a": s.clone()}})
                    }
                })
                .collect();
            s = json!({"anyOf": branches});
        }
        s
    }

    #[test]
    fn a_pathological_union_nest_cannot_prove_within_the_budget() {
        let reader = union_nest(6, 4, true);
        let writer = union_nest(6, 4, false);
        // Within the hub's 64 KiB limit, yet about 1.7 million comparisons.
        assert!(crate::store::canonical(&reader).len() < 64 * 1024);
        let started = std::time::Instant::now();
        let outcome = check_line(spec("BACKWARD"), Role::Payload, &reader, &[&writer]);
        // Under a second optimised (about 0.2 s); an unoptimised test build is a few times slower.
        let limit = if cfg!(debug_assertions) { 5 } else { 1 };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(limit),
            "took {:?}",
            started.elapsed()
        );
        assert!(
            matches!(&outcome, Outcome::CannotProve(r) if r.iter().any(|r| r.ends_with(TOO_COMPLEX))),
            "{outcome:?}"
        );
        // Shallower, the same nest is compared in full: compatible (the last branch reads it).
        let (r, w) = (union_nest(6, 2, true), union_nest(6, 2, false));
        assert_eq!(
            check_line(spec("BACKWARD"), Role::Payload, &r, &[&w]),
            Outcome::Compatible
        );
        // A small budget runs out on an ordinary document too; a large one does not.
        let small = order(json!({}), &["id"]);
        let doc = Doc::generated(&small);
        assert_eq!(
            check_line_within(spec("FULL"), Role::Payload, doc, &[doc], 1_000),
            Outcome::Compatible
        );
        assert!(matches!(
            check_line_within(spec("FULL"), Role::Payload, doc, &[doc], 1),
            Outcome::CannotProve(_)
        ));
    }
}
