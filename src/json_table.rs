//! Table-valued JSON functions. A cursor owns one validated JSONB document
//! and one frame per open container. It never collects all generated rows.
use super::*;
use crate::ast::ColumnDef;
use crate::catalog::Table;
use crate::value::{DataType, Row};
use std::sync::OnceLock;

const NAMES: [&str; 4] = ["json_each", "json_tree", "jsonb_each", "jsonb_tree"];

pub(crate) fn schema(name: &str, args: &[Expr]) -> Result<&'static Table> {
    let Some(index) = NAMES.iter().position(|n| n.eq_ignore_ascii_case(name)) else {
        return Err(Error::new(format!("unknown table function: {name}")));
    };
    if !(1..=2).contains(&args.len()) {
        return Err(Error::new(format!("{name} expects one or two arguments")));
    }
    static TABLES: [OnceLock<Table>; 4] = [const { OnceLock::new() }; 4];
    Ok(TABLES[index].get_or_init(|| {
        let mut columns: Vec<ColumnDef> = [
            "key", "value", "type", "atom", "id", "parent", "fullkey", "path",
        ]
        .into_iter()
        .map(|field| ColumnDef {
            name: field.into(),
            data_type: if matches!(field, "id" | "parent") {
                DataType::Integer
            } else {
                DataType::Text
            },
            not_null: false,
            primary_key: false,
            unique: false,
            default: None,
            autoincrement: false,
            collation: None,
            hidden: false,
        })
        .collect();
        for field in ["json", "root"] {
            columns.push(ColumnDef {
                name: field.into(),
                data_type: DataType::Text,
                not_null: false,
                primary_key: false,
                unique: false,
                default: None,
                autoincrement: false,
                collation: None,
                hidden: true,
            });
        }
        Table {
            name: NAMES[index].to_string(),
            columns,
            indexes: Default::default(),
            rows: Vec::new(),
        }
    }))
}

fn malformed() -> Error {
    Error::new("malformed JSON")
}

/// Offsets include an object's label in its identity, but exclude the label
/// from the value returned for that member.
struct Node {
    id: usize,
    start: usize,
    body: usize,
    end: usize,
    kind: u8,
    key: Value,
}
impl Node {
    fn at(doc: &[u8], id: usize, start: usize, end: usize, key: Value) -> Result<Self> {
        let (kind, header, len) =
            binary::element(doc.get(start..end).ok_or_else(malformed)?).ok_or_else(malformed)?;
        Ok(Self {
            id,
            start,
            body: start + header,
            end: start + len,
            kind,
            key,
        })
    }
    fn children(&self, path_len: usize) -> Option<Frame> {
        matches!(self.kind, 11 | 12).then_some(Frame {
            id: self.id,
            offset: self.body,
            end: self.end,
            object: self.kind == 12,
            ordinal: 0,
            path_len,
        })
    }
}

struct Frame {
    id: usize,
    offset: usize,
    end: usize,
    object: bool,
    ordinal: usize,
    path_len: usize,
}
impl Frame {
    fn child(&mut self, doc: &[u8]) -> Result<Option<Node>> {
        let id = self.offset;
        if id == self.end {
            return Ok(None);
        }
        let key = if self.object {
            let (_, _, len) = binary::element(&doc[id..self.end]).ok_or_else(malformed)?;
            self.offset += len;
            let Json::String(key) =
                binary::decode(&doc[id..self.offset]).map_err(|_| malformed())?
            else {
                return Err(malformed());
            };
            Value::Text(key)
        } else {
            Value::Integer(self.ordinal as i64)
        };
        let node = Node::at(doc, id, self.offset, self.end, key)?;
        self.offset = node.end;
        self.ordinal += 1;
        Ok(Some(node))
    }
    fn find(mut self, doc: &[u8], step: &PathStep, b: &Bindings<'_>) -> Result<Option<Node>> {
        let wanted = match step {
            PathStep::Key(key) if self.object => Value::Text(key.clone()),
            PathStep::Index(index) if !self.object => {
                let mut len = 0;
                if matches!(index, PathIndex::FromEnd(_)) {
                    let mut offset = self.offset;
                    while offset < self.end {
                        b.step(1)?;
                        offset += binary::element(&doc[offset..self.end])
                            .ok_or_else(malformed)?
                            .2;
                        len += 1;
                    }
                }
                match index {
                    PathIndex::At(i) => Value::Integer(*i as i64),
                    _ => match resolve_index(*index, len) {
                        Some(i) => Value::Integer(i as i64),
                        None => return Ok(None),
                    },
                }
            }
            _ => return Ok(None),
        };
        while let Some(node) = self.child(doc)? {
            b.step(1)?;
            if node.key == wanted {
                return Ok(Some(node));
            }
        }
        Ok(None)
    }
}

fn append_key(path: &mut String, key: &Value) {
    match key {
        Value::Integer(index) => {
            path.push('[');
            path.push_str(&index.to_string());
            path.push(']');
        }
        Value::Text(label) => {
            path.push('.');
            if label
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
                && label.bytes().all(|ch| ch.is_ascii_alphanumeric())
            {
                path.push_str(label);
            } else {
                write_string(label, path);
            }
        }
        _ => {}
    }
}

#[derive(Default)]
pub(crate) struct Rows {
    doc: Vec<u8>,
    doc_text: String,
    root_path: String,
    tree: bool,
    binary: bool,
    root: Option<(Node, String)>,
    path: String,
    stack: Vec<Frame>,
}

pub(crate) fn rows(name: &str, args: &[Expr], scope: &Scope, b: &Bindings<'_>) -> Result<Rows> {
    let name = &schema(name, args)?.name;
    let input = eval_expr_bound(&args[0], scope, None, b)?;
    let path = match args.get(1) {
        Some(arg) => match eval_expr_bound(arg, scope, None, b)? {
            Value::Null => return Ok(Rows::default()),
            Value::Text(path) => path,
            _ => return Err(Error::new("invalid JSON path")),
        },
        None => "$".to_owned(),
    };
    if input.is_null() {
        return Ok(Rows::default());
    }
    let root_path = path.clone();
    let original = match &input {
        Value::Text(text) => Some(text.clone()),
        _ => None,
    };
    let steps = parse_path_mode(&path, false).map_err(|_| Error::new("invalid JSON path"))?;
    let doc = match input {
        Value::Blob(data) if !data.starts_with(JSONB_MAGIC) => {
            binary::decode(&data).map_err(|_| malformed())?;
            data
        }
        input => jsonb_encode(&json_input(input)?),
    };
    let doc_text = original.unwrap_or_else(|| {
        binary::decode(&doc)
            .map(|json| render_compact(&json))
            .unwrap_or_default()
    });
    let tree = name.ends_with("_tree");
    let mut node = Node::at(&doc, 0, 0, doc.len(), Value::Null)?;
    let mut parent_path = String::from("$");
    for step in &steps {
        let Some(children) = node.children(0) else {
            return Ok(Rows::default());
        };
        let Some(child) = children.find(&doc, step, b)? else {
            return Ok(Rows::default());
        };
        append_key(&mut parent_path, &node.key);
        node = child;
    }
    let mut rows = Rows {
        doc,
        doc_text,
        root_path,
        tree,
        binary: name.starts_with("jsonb_"),
        path,
        ..Default::default()
    };
    if !tree {
        if let Some(children) = node.children(rows.path.len()) {
            rows.stack.push(children);
            return Ok(rows);
        }
        node.key = Value::Null;
        parent_path.clone_from(&rows.path);
    }
    rows.root = Some((node, parent_path));
    Ok(rows)
}

impl Rows {
    fn visit(&mut self) -> Result<Option<(u64, Row)>> {
        let (node, parent, path) = if let Some((node, parent_path)) = self.root.take() {
            (node, Value::Null, parent_path)
        } else {
            loop {
                let Some(frame) = self.stack.last_mut() else {
                    return Ok(None);
                };
                self.path.truncate(frame.path_len);
                if let Some(node) = frame.child(&self.doc)? {
                    let path = self.path.clone();
                    append_key(&mut self.path, &node.key);
                    let parent = if self.tree {
                        Value::Integer(frame.id as i64)
                    } else {
                        Value::Null
                    };
                    break (node, parent, path);
                }
                self.stack.pop();
            }
        };
        let bytes = &self.doc[node.start..node.end];
        let (value, kind, atom) = if let Some(children) = node.children(self.path.len()) {
            if self.tree {
                self.stack.push(children);
            }
            let kind = if node.kind == 11 { "array" } else { "object" };
            let value = if self.binary {
                Value::Blob(bytes.to_vec())
            } else {
                Value::Text(render_compact(
                    &binary::decode(bytes).map_err(|_| malformed())?,
                ))
            };
            (value, kind, Value::Null)
        } else {
            let json = binary::decode(bytes).map_err(|_| malformed())?;
            let value = sql_value(&json);
            (value.clone(), json_type(&json), value)
        };
        Ok(Some((
            node.id as u64,
            vec![
                node.key,
                value,
                Value::Text(kind.into()),
                atom,
                Value::Integer(node.id as i64),
                parent,
                Value::Text(self.path.clone()),
                Value::Text(path),
                Value::Text(self.doc_text.clone()),
                Value::Text(self.root_path.clone()),
            ],
        )))
    }
}
impl Iterator for Rows {
    type Item = Result<(u64, Row)>;
    fn next(&mut self) -> Option<Self::Item> {
        let item = self.visit();
        if item.is_err() {
            self.stack.clear();
            self.root = None;
        }
        item.transpose()
    }
}
