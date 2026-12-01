//! 纯 Rust 只读 Python Pickle (Protocol 2~5) 数据解析器。
//! 使用 `Rc<RefCell<_>>` 精确还原 Python Pickle 的共享对象图与先 `MEMOIZE` 后 `BUILD/SETITEMS/APPENDS` 语义，
//! 且绝不执行任何 Python 代码。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PickleError {
    #[error("Pickle 数据意外截断（偏移 {0}）")]
    UnexpectedEof(usize),
    #[error("不支持的 Pickle 操作码 0x{0:02x}（偏移 {1}）")]
    UnsupportedOpcode(u8, usize),
    #[error("Pickle 栈结构异常: {0}")]
    InvalidStack(String),
}

#[derive(Debug, Clone)]
pub struct PickleObject {
    pub class_name: String,
    pub args: Vec<PickleValue>,
    pub state: Option<Box<PickleValue>>,
    pub list_items: Vec<PickleValue>,
    pub dict_items: Vec<(PickleValue, PickleValue)>,
}

#[derive(Debug, Clone)]
pub enum PickleValue {
    Mark,
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    Tuple(Vec<PickleValue>),
    List(Rc<RefCell<Vec<PickleValue>>>),
    Dict(Rc<RefCell<Vec<(PickleValue, PickleValue)>>>),
    Set(Rc<RefCell<Vec<PickleValue>>>),
    Global(String),
    Object(Rc<RefCell<PickleObject>>),
}

impl PickleValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            PickleValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            PickleValue::Int(i) => Some(*i),
            PickleValue::Bool(b) => Some(if *b { 1 } else { 0 }),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            PickleValue::Float(f) => Some(*f),
            PickleValue::Int(i) => Some(*i as f64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            PickleValue::Bool(b) => Some(*b),
            PickleValue::Int(i) => Some(*i != 0),
            _ => None,
        }
    }

    pub fn dict_get(&self, key: &str) -> Option<PickleValue> {
        match self {
            PickleValue::Dict(pairs) => pairs
                .borrow()
                .iter()
                .rev()
                .find(|(k, _)| k.as_str() == Some(key))
                .map(|(_, v)| v.clone()),
            PickleValue::Object(obj) => {
                let b = obj.borrow();
                if let Some(found) = b
                    .dict_items
                    .iter()
                    .rev()
                    .find(|(k, _)| k.as_str() == Some(key))
                    .map(|(_, v)| v.clone())
                {
                    return Some(found);
                }
                if let Some(state) = b.state.as_deref() {
                    if let Some(v) = state.dict_get(key) {
                        return Some(v);
                    }
                    if let PickleValue::Tuple(parts) = state {
                        for p in parts {
                            if let Some(v) = p.dict_get(key) {
                                return Some(v);
                            }
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    pub fn to_vec(&self) -> Option<Vec<PickleValue>> {
        match self {
            PickleValue::Tuple(v) => Some(v.clone()),
            PickleValue::List(v) | PickleValue::Set(v) => Some(v.borrow().clone()),
            PickleValue::Object(obj) => Some(obj.borrow().list_items.clone()),
            _ => None,
        }
    }

    pub fn dict_entries(&self) -> Vec<(PickleValue, PickleValue)> {
        match self {
            PickleValue::Dict(pairs) => pairs.borrow().clone(),
            PickleValue::Object(obj) => {
                let b = obj.borrow();
                let mut out = b.dict_items.clone();
                if let Some(state) = b.state.as_deref() {
                    match state {
                        PickleValue::Dict(pairs) => out.extend(pairs.borrow().iter().cloned()),
                        PickleValue::Tuple(parts) => {
                            for p in parts {
                                if let PickleValue::Dict(pairs) = p {
                                    out.extend(pairs.borrow().iter().cloned());
                                }
                            }
                        }
                        _ => {}
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }

    pub fn to_json_lossy(&self) -> serde_json::Value {
        self.to_json_depth(0)
    }

    fn to_json_depth(&self, depth: usize) -> serde_json::Value {
        if depth > 12 {
            return serde_json::Value::Null;
        }
        match self {
            PickleValue::None | PickleValue::Mark => serde_json::Value::Null,
            PickleValue::Bool(b) => serde_json::Value::Bool(*b),
            PickleValue::Int(i) => serde_json::json!(*i),
            PickleValue::Float(f) => serde_json::json!(*f),
            PickleValue::Str(s) => serde_json::Value::String(s.clone()),
            PickleValue::Bytes(b) => {
                serde_json::Value::String(String::from_utf8_lossy(b).into_owned())
            }
            PickleValue::Tuple(v) => {
                serde_json::Value::Array(v.iter().map(|x| x.to_json_depth(depth + 1)).collect())
            }
            PickleValue::List(v) | PickleValue::Set(v) => serde_json::Value::Array(
                v.borrow()
                    .iter()
                    .map(|x| x.to_json_depth(depth + 1))
                    .collect(),
            ),
            PickleValue::Dict(pairs) => {
                let mut map = serde_json::Map::new();
                for (k, v) in pairs.borrow().iter() {
                    if let Some(ks) = k.as_str() {
                        map.insert(ks.to_string(), v.to_json_depth(depth + 1));
                    }
                }
                serde_json::Value::Object(map)
            }
            PickleValue::Global(name) => serde_json::Value::String(name.clone()),
            PickleValue::Object(obj) => {
                let b = obj.borrow();
                if !b.list_items.is_empty() && b.dict_items.is_empty() {
                    return serde_json::Value::Array(
                        b.list_items
                            .iter()
                            .map(|x| x.to_json_depth(depth + 1))
                            .collect(),
                    );
                }
                if !b.dict_items.is_empty() {
                    let mut map = serde_json::Map::new();
                    for (k, v) in &b.dict_items {
                        if let Some(ks) = k.as_str() {
                            map.insert(ks.to_string(), v.to_json_depth(depth + 1));
                        }
                    }
                    return serde_json::Value::Object(map);
                }
                serde_json::Value::String(format!("<{}>", b.class_name))
            }
        }
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_u8(&mut self) -> Result<u8, PickleError> {
        if self.pos >= self.data.len() {
            return Err(PickleError::UnexpectedEof(self.pos));
        }
        let b = self.data[self.pos];
        self.pos += 1;
        Ok(b)
    }

    fn read_exact(&mut self, n: usize) -> Result<&'a [u8], PickleError> {
        if self.pos + n > self.data.len() {
            return Err(PickleError::UnexpectedEof(self.pos));
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn read_line(&mut self) -> Result<&'a [u8], PickleError> {
        let start = self.pos;
        while self.pos < self.data.len() {
            if self.data[self.pos] == b'\n' {
                let line = &self.data[start..self.pos];
                self.pos += 1;
                return Ok(line.strip_suffix(b"\r").unwrap_or(line));
            }
            self.pos += 1;
        }
        Err(PickleError::UnexpectedEof(start))
    }
}

fn pop_to_mark(stack: &mut Vec<PickleValue>) -> Vec<PickleValue> {
    let mut items = Vec::new();
    while let Some(v) = stack.pop() {
        if matches!(v, PickleValue::Mark) {
            break;
        }
        items.push(v);
    }
    items.reverse();
    items
}

fn decode_signed_le(bytes: &[u8]) -> i64 {
    if bytes.is_empty() {
        return 0;
    }
    let neg = (bytes[bytes.len() - 1] & 0x80) != 0;
    let mut val: i64 = if neg { -1 } else { 0 };
    for (i, &b) in bytes.iter().enumerate().take(8) {
        val &= !(0xffi64 << (i * 8));
        val |= (b as i64) << (i * 8);
    }
    val
}

pub fn parse_pickle(data: &[u8]) -> Result<PickleValue, PickleError> {
    let mut r = Reader::new(data);
    let mut stack: Vec<PickleValue> = Vec::with_capacity(256);
    let mut memo: HashMap<u32, PickleValue> = HashMap::new();

    while r.pos < r.data.len() {
        let op_pos = r.pos;
        let op = r.read_u8()?;
        match op {
            0x80 => {
                let _proto = r.read_u8()?;
            }
            0x95 => {
                let _frame_len = r.read_exact(8)?;
            }
            b'.' => break,
            b'(' => stack.push(PickleValue::Mark),
            b'N' => stack.push(PickleValue::None),
            0x88 => stack.push(PickleValue::Bool(true)),
            0x89 => stack.push(PickleValue::Bool(false)),
            b'I' => {
                let line = String::from_utf8_lossy(r.read_line()?);
                if line == "01" {
                    stack.push(PickleValue::Bool(true));
                } else if line == "00" {
                    stack.push(PickleValue::Bool(false));
                } else {
                    stack.push(PickleValue::Int(line.trim().parse().unwrap_or(0)));
                }
            }
            b'K' => stack.push(PickleValue::Int(r.read_u8()? as i64)),
            b'M' => {
                let b = r.read_exact(2)?;
                stack.push(PickleValue::Int(u16::from_le_bytes([b[0], b[1]]) as i64));
            }
            b'J' => {
                let b = r.read_exact(4)?;
                stack.push(PickleValue::Int(
                    i32::from_le_bytes(b.try_into().unwrap()) as i64,
                ));
            }
            0x8a => {
                let n = r.read_u8()? as usize;
                let bytes = r.read_exact(n)?;
                stack.push(PickleValue::Int(decode_signed_le(bytes)));
            }
            0x8b => {
                let b = r.read_exact(4)?;
                let n = u32::from_le_bytes(b.try_into().unwrap()) as usize;
                let bytes = r.read_exact(n)?;
                stack.push(PickleValue::Int(decode_signed_le(bytes)));
            }
            b'G' => {
                let b = r.read_exact(8)?;
                stack.push(PickleValue::Float(f64::from_be_bytes(
                    b.try_into().unwrap(),
                )));
            }
            b'F' => {
                let line = String::from_utf8_lossy(r.read_line()?);
                stack.push(PickleValue::Float(line.trim().parse().unwrap_or(0.0)));
            }
            b'V' => {
                let line = String::from_utf8_lossy(r.read_line()?);
                stack.push(PickleValue::Str(line.into_owned()));
            }
            b'S' => {
                let line = String::from_utf8_lossy(r.read_line()?);
                let s = line.trim().trim_matches(|c| c == '\'' || c == '"');
                stack.push(PickleValue::Str(s.to_string()));
            }
            b'U' => {
                let n = r.read_u8()? as usize;
                let bytes = r.read_exact(n)?;
                stack.push(PickleValue::Str(
                    String::from_utf8_lossy(bytes).into_owned(),
                ));
            }
            b'T' => {
                let b = r.read_exact(4)?;
                let n = u32::from_le_bytes(b.try_into().unwrap()) as usize;
                let bytes = r.read_exact(n)?;
                stack.push(PickleValue::Str(
                    String::from_utf8_lossy(bytes).into_owned(),
                ));
            }
            0x8c => {
                let n = r.read_u8()? as usize;
                let bytes = r.read_exact(n)?;
                stack.push(PickleValue::Str(
                    String::from_utf8_lossy(bytes).into_owned(),
                ));
            }
            b'X' => {
                let b = r.read_exact(4)?;
                let n = u32::from_le_bytes(b.try_into().unwrap()) as usize;
                let bytes = r.read_exact(n)?;
                stack.push(PickleValue::Str(
                    String::from_utf8_lossy(bytes).into_owned(),
                ));
            }
            0x8d => {
                let b = r.read_exact(8)?;
                let n = u64::from_le_bytes(b.try_into().unwrap()) as usize;
                let bytes = r.read_exact(n)?;
                stack.push(PickleValue::Str(
                    String::from_utf8_lossy(bytes).into_owned(),
                ));
            }
            b'C' => {
                let n = r.read_u8()? as usize;
                let bytes = r.read_exact(n)?;
                stack.push(PickleValue::Bytes(bytes.to_vec()));
            }
            b'B' => {
                let b = r.read_exact(4)?;
                let n = u32::from_le_bytes(b.try_into().unwrap()) as usize;
                let bytes = r.read_exact(n)?;
                stack.push(PickleValue::Bytes(bytes.to_vec()));
            }
            0x8e | 0x96 => {
                let b = r.read_exact(8)?;
                let n = u64::from_le_bytes(b.try_into().unwrap()) as usize;
                let bytes = r.read_exact(n)?;
                stack.push(PickleValue::Bytes(bytes.to_vec()));
            }
            b')' => stack.push(PickleValue::Tuple(Vec::new())),
            0x85 => {
                let a = stack.pop().unwrap_or(PickleValue::None);
                stack.push(PickleValue::Tuple(vec![a]));
            }
            0x86 => {
                let b = stack.pop().unwrap_or(PickleValue::None);
                let a = stack.pop().unwrap_or(PickleValue::None);
                stack.push(PickleValue::Tuple(vec![a, b]));
            }
            0x87 => {
                let c = stack.pop().unwrap_or(PickleValue::None);
                let b = stack.pop().unwrap_or(PickleValue::None);
                let a = stack.pop().unwrap_or(PickleValue::None);
                stack.push(PickleValue::Tuple(vec![a, b, c]));
            }
            b't' => {
                let items = pop_to_mark(&mut stack);
                stack.push(PickleValue::Tuple(items));
            }
            b']' => stack.push(PickleValue::List(Rc::new(RefCell::new(Vec::new())))),
            b'l' => {
                let items = pop_to_mark(&mut stack);
                stack.push(PickleValue::List(Rc::new(RefCell::new(items))));
            }
            b'}' => stack.push(PickleValue::Dict(Rc::new(RefCell::new(Vec::new())))),
            b'd' => {
                let items = pop_to_mark(&mut stack);
                let mut pairs = Vec::new();
                let mut it = items.into_iter();
                while let (Some(k), Some(v)) = (it.next(), it.next()) {
                    pairs.push((k, v));
                }
                stack.push(PickleValue::Dict(Rc::new(RefCell::new(pairs))));
            }
            0x8f => stack.push(PickleValue::Set(Rc::new(RefCell::new(Vec::new())))),
            0x90 => {
                let items = pop_to_mark(&mut stack);
                match stack.last() {
                    Some(PickleValue::Set(s)) => s.borrow_mut().extend(items),
                    Some(PickleValue::Object(rc)) => rc.borrow_mut().list_items.extend(items),
                    _ => {}
                }
            }
            0x91 => {
                let items = pop_to_mark(&mut stack);
                stack.push(PickleValue::Set(Rc::new(RefCell::new(items))));
            }
            b'a' => {
                let val = stack.pop().unwrap_or(PickleValue::None);
                match stack.last() {
                    Some(PickleValue::List(list)) => list.borrow_mut().push(val),
                    Some(PickleValue::Object(rc)) => rc.borrow_mut().list_items.push(val),
                    _ => {}
                }
            }
            b'e' => {
                let items = pop_to_mark(&mut stack);
                match stack.last() {
                    Some(PickleValue::List(list)) => list.borrow_mut().extend(items),
                    Some(PickleValue::Object(rc)) => rc.borrow_mut().list_items.extend(items),
                    _ => {}
                }
            }
            b's' => {
                let val = stack.pop().unwrap_or(PickleValue::None);
                let key = stack.pop().unwrap_or(PickleValue::None);
                match stack.last() {
                    Some(PickleValue::Dict(d)) => d.borrow_mut().push((key, val)),
                    Some(PickleValue::Object(rc)) => rc.borrow_mut().dict_items.push((key, val)),
                    _ => {}
                }
            }
            b'u' => {
                let items = pop_to_mark(&mut stack);
                let mut it = items.into_iter();
                while let (Some(k), Some(v)) = (it.next(), it.next()) {
                    match stack.last() {
                        Some(PickleValue::Dict(d)) => d.borrow_mut().push((k, v)),
                        Some(PickleValue::Object(rc)) => rc.borrow_mut().dict_items.push((k, v)),
                        _ => {}
                    }
                }
            }
            b'c' => {
                let module = String::from_utf8_lossy(r.read_line()?).into_owned();
                let name = String::from_utf8_lossy(r.read_line()?).into_owned();
                stack.push(PickleValue::Global(format!("{module}.{name}")));
            }
            0x93 => {
                let name = stack
                    .pop()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                let module = stack
                    .pop()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                stack.push(PickleValue::Global(format!("{module}.{name}")));
            }
            0x81 => {
                let args = stack.pop().unwrap_or(PickleValue::Tuple(Vec::new()));
                let cls = stack.pop().unwrap_or(PickleValue::None);
                let class_name = match cls {
                    PickleValue::Global(g) => g,
                    _ => "unknown".into(),
                };
                let arg_vec = match args {
                    PickleValue::Tuple(t) => t,
                    other => vec![other],
                };
                stack.push(PickleValue::Object(Rc::new(RefCell::new(PickleObject {
                    class_name,
                    args: arg_vec,
                    state: None,
                    list_items: Vec::new(),
                    dict_items: Vec::new(),
                }))));
            }
            0x92 => {
                let _kwargs = stack.pop();
                let args = stack.pop().unwrap_or(PickleValue::Tuple(Vec::new()));
                let cls = stack.pop().unwrap_or(PickleValue::None);
                let class_name = match cls {
                    PickleValue::Global(g) => g,
                    _ => "unknown".into(),
                };
                let arg_vec = match args {
                    PickleValue::Tuple(t) => t,
                    other => vec![other],
                };
                stack.push(PickleValue::Object(Rc::new(RefCell::new(PickleObject {
                    class_name,
                    args: arg_vec,
                    state: None,
                    list_items: Vec::new(),
                    dict_items: Vec::new(),
                }))));
            }
            b'R' => {
                let args = stack.pop().unwrap_or(PickleValue::Tuple(Vec::new()));
                let func = stack.pop().unwrap_or(PickleValue::None);
                let class_name = match func {
                    PickleValue::Global(g) => g,
                    _ => "callable".into(),
                };
                let arg_vec = match args {
                    PickleValue::Tuple(t) => t,
                    other => vec![other],
                };
                if class_name == "builtins.set" || class_name == "builtins.frozenset" {
                    let items = arg_vec
                        .into_iter()
                        .next()
                        .and_then(|v| v.to_vec())
                        .unwrap_or_default();
                    stack.push(PickleValue::Set(Rc::new(RefCell::new(items))));
                } else if class_name == "copyreg._reconstructor" && !arg_vec.is_empty() {
                    let real_cls = match &arg_vec[0] {
                        PickleValue::Global(g) => g.clone(),
                        _ => class_name,
                    };
                    stack.push(PickleValue::Object(Rc::new(RefCell::new(PickleObject {
                        class_name: real_cls,
                        args: arg_vec,
                        state: None,
                        list_items: Vec::new(),
                        dict_items: Vec::new(),
                    }))));
                } else {
                    stack.push(PickleValue::Object(Rc::new(RefCell::new(PickleObject {
                        class_name,
                        args: arg_vec,
                        state: None,
                        list_items: Vec::new(),
                        dict_items: Vec::new(),
                    }))));
                }
            }
            b'b' => {
                let state = stack.pop().unwrap_or(PickleValue::None);
                if let Some(PickleValue::Object(rc)) = stack.last() {
                    rc.borrow_mut().state = Some(Box::new(state));
                }
            }
            b'p' => {
                let line = String::from_utf8_lossy(r.read_line()?);
                let idx = line.trim().parse::<u32>().unwrap_or(0);
                if let Some(top) = stack.last().cloned() {
                    memo.insert(idx, top);
                }
            }
            b'q' => {
                let idx = r.read_u8()? as u32;
                if let Some(top) = stack.last().cloned() {
                    memo.insert(idx, top);
                }
            }
            b'r' => {
                let b = r.read_exact(4)?;
                let idx = u32::from_le_bytes(b.try_into().unwrap());
                if let Some(top) = stack.last().cloned() {
                    memo.insert(idx, top);
                }
            }
            0x94 => {
                let idx = memo.len() as u32;
                if let Some(top) = stack.last().cloned() {
                    memo.insert(idx, top);
                }
            }
            b'g' => {
                let line = String::from_utf8_lossy(r.read_line()?);
                let idx = line.trim().parse::<u32>().unwrap_or(0);
                stack.push(memo.get(&idx).cloned().unwrap_or(PickleValue::None));
            }
            b'h' => {
                let idx = r.read_u8()? as u32;
                stack.push(memo.get(&idx).cloned().unwrap_or(PickleValue::None));
            }
            b'j' => {
                let b = r.read_exact(4)?;
                let idx = u32::from_le_bytes(b.try_into().unwrap());
                stack.push(memo.get(&idx).cloned().unwrap_or(PickleValue::None));
            }
            b'0' => {
                let _ = stack.pop();
            }
            b'1' => {
                let _ = pop_to_mark(&mut stack);
            }
            b'2' => {
                if let Some(top) = stack.last().cloned() {
                    stack.push(top);
                }
            }
            0x82 | 0x83 | 0x84 => {
                let n = match op {
                    0x82 => 1,
                    0x83 => 2,
                    _ => 4,
                };
                let _ = r.read_exact(n)?;
                stack.push(PickleValue::None);
            }
            _ => return Err(PickleError::UnsupportedOpcode(op, op_pos)),
        }
    }

    stack
        .pop()
        .ok_or_else(|| PickleError::InvalidStack("解析结束但栈为空".into()))
}
