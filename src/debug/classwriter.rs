//! A small class file writer for generated lambda classes.
//!
//! The writer emits Java 6/8 compatible class files (version 52) with a
//! `StackMapTable` computed from an abstract interpretation of the generated
//! bytecode. Only the bytecode shapes the lambda compiler produces are
//! supported.

#![allow(dead_code)]

use std::collections::HashMap;

pub const ACC_PUBLIC: u16 = 0x0001;
pub const ACC_PRIVATE: u16 = 0x0002;
pub const ACC_STATIC: u16 = 0x0008;
pub const ACC_FINAL: u16 = 0x0010;
pub const ACC_SUPER: u16 = 0x0020;
pub const ACC_SYNTHETIC: u16 = 0x1000;

// Opcodes.
pub const NOP: u8 = 0x00;
pub const ACONST_NULL: u8 = 0x01;
pub const ICONST_M1: u8 = 0x02;
pub const ICONST_0: u8 = 0x03;
pub const ICONST_1: u8 = 0x04;
pub const ICONST_2: u8 = 0x05;
pub const ICONST_3: u8 = 0x06;
pub const ICONST_4: u8 = 0x07;
pub const ICONST_5: u8 = 0x08;
pub const LCONST_0: u8 = 0x09;
pub const LCONST_1: u8 = 0x0a;
pub const FCONST_0: u8 = 0x0b;
pub const FCONST_1: u8 = 0x0c;
pub const FCONST_2: u8 = 0x0d;
pub const DCONST_0: u8 = 0x0e;
pub const DCONST_1: u8 = 0x0f;
pub const BIPUSH: u8 = 0x10;
pub const SIPUSH: u8 = 0x11;
pub const LDC: u8 = 0x12;
pub const LDC_W: u8 = 0x13;
pub const LDC2_W: u8 = 0x14;
pub const ILOAD: u8 = 0x15;
pub const LLOAD: u8 = 0x16;
pub const FLOAD: u8 = 0x17;
pub const DLOAD: u8 = 0x18;
pub const ALOAD: u8 = 0x19;
pub const ILOAD_0: u8 = 0x1a;
pub const ILOAD_3: u8 = 0x1d;
pub const LLOAD_0: u8 = 0x1e;
pub const LLOAD_3: u8 = 0x21;
pub const FLOAD_0: u8 = 0x22;
pub const FLOAD_3: u8 = 0x25;
pub const DLOAD_0: u8 = 0x26;
pub const DLOAD_3: u8 = 0x29;
pub const ALOAD_0: u8 = 0x2a;
pub const ALOAD_3: u8 = 0x2d;
pub const IALOAD: u8 = 0x2e;
pub const LALOAD: u8 = 0x2f;
pub const FALOAD: u8 = 0x30;
pub const DALOAD: u8 = 0x31;
pub const AALOAD: u8 = 0x32;
pub const BALOAD: u8 = 0x33;
pub const CALOAD: u8 = 0x34;
pub const SALOAD: u8 = 0x35;
pub const ISTORE: u8 = 0x36;
pub const LSTORE: u8 = 0x37;
pub const FSTORE: u8 = 0x38;
pub const DSTORE: u8 = 0x39;
pub const ASTORE: u8 = 0x3a;
pub const ISTORE_0: u8 = 0x3b;
pub const ISTORE_3: u8 = 0x3e;
pub const LSTORE_0: u8 = 0x3f;
pub const LSTORE_3: u8 = 0x42;
pub const FSTORE_0: u8 = 0x43;
pub const FSTORE_3: u8 = 0x46;
pub const DSTORE_0: u8 = 0x47;
pub const DSTORE_3: u8 = 0x4a;
pub const ASTORE_0: u8 = 0x4b;
pub const ASTORE_3: u8 = 0x4e;
pub const IASTORE: u8 = 0x4f;
pub const LASTORE: u8 = 0x50;
pub const FASTORE: u8 = 0x51;
pub const DASTORE: u8 = 0x52;
pub const AASTORE: u8 = 0x53;
pub const BASTORE: u8 = 0x54;
pub const CASTORE: u8 = 0x55;
pub const SASTORE: u8 = 0x56;
pub const POP: u8 = 0x57;
pub const POP2: u8 = 0x58;
pub const DUP: u8 = 0x59;
pub const DUP_X1: u8 = 0x5a;
pub const DUP_X2: u8 = 0x5b;
pub const DUP2: u8 = 0x5c;
pub const SWAP: u8 = 0x5f;
pub const IADD: u8 = 0x60;
pub const LADD: u8 = 0x61;
pub const FADD: u8 = 0x62;
pub const DADD: u8 = 0x63;
pub const ISUB: u8 = 0x64;
pub const LSUB: u8 = 0x65;
pub const FSUB: u8 = 0x66;
pub const DSUB: u8 = 0x67;
pub const IMUL: u8 = 0x68;
pub const LMUL: u8 = 0x69;
pub const FMUL: u8 = 0x6a;
pub const DMUL: u8 = 0x6b;
pub const IDIV: u8 = 0x6c;
pub const LDIV: u8 = 0x6d;
pub const FDIV: u8 = 0x6e;
pub const DDIV: u8 = 0x6f;
pub const IREM: u8 = 0x70;
pub const LREM: u8 = 0x71;
pub const FREM: u8 = 0x72;
pub const DREM: u8 = 0x73;
pub const INEG: u8 = 0x74;
pub const LNEG: u8 = 0x75;
pub const FNEG: u8 = 0x76;
pub const DNEG: u8 = 0x77;
pub const ISHL: u8 = 0x78;
pub const LSHL: u8 = 0x79;
pub const ISHR: u8 = 0x7a;
pub const LSHR: u8 = 0x7b;
pub const IUSHR: u8 = 0x7c;
pub const LUSHR: u8 = 0x7d;
pub const IAND: u8 = 0x7e;
pub const LAND: u8 = 0x7f;
pub const IOR: u8 = 0x80;
pub const LOR: u8 = 0x81;
pub const IXOR: u8 = 0x82;
pub const LXOR: u8 = 0x83;
pub const IINC: u8 = 0x84;
pub const I2L: u8 = 0x85;
pub const I2F: u8 = 0x86;
pub const I2D: u8 = 0x87;
pub const L2I: u8 = 0x88;
pub const L2F: u8 = 0x89;
pub const L2D: u8 = 0x8a;
pub const F2I: u8 = 0x8b;
pub const F2L: u8 = 0x8c;
pub const F2D: u8 = 0x8d;
pub const D2I: u8 = 0x8e;
pub const D2L: u8 = 0x8f;
pub const D2F: u8 = 0x90;
pub const I2B: u8 = 0x91;
pub const I2C: u8 = 0x92;
pub const I2S: u8 = 0x93;
pub const LCMP: u8 = 0x94;
pub const FCMPL: u8 = 0x95;
pub const FCMPG: u8 = 0x96;
pub const DCMPL: u8 = 0x97;
pub const DCMPG: u8 = 0x98;
pub const IFEQ: u8 = 0x99;
pub const IFNE: u8 = 0x9a;
pub const IFLT: u8 = 0x9b;
pub const IFGE: u8 = 0x9c;
pub const IFGT: u8 = 0x9d;
pub const IFLE: u8 = 0x9e;
pub const IF_ICMPEQ: u8 = 0x9f;
pub const IF_ICMPNE: u8 = 0xa0;
pub const IF_ICMPLT: u8 = 0xa1;
pub const IF_ICMPGE: u8 = 0xa2;
pub const IF_ICMPGT: u8 = 0xa3;
pub const IF_ICMPLE: u8 = 0xa4;
pub const IF_ACMPEQ: u8 = 0xa5;
pub const IF_ACMPNE: u8 = 0xa6;
pub const GOTO: u8 = 0xa7;
pub const IRETURN: u8 = 0xac;
pub const LRETURN: u8 = 0xad;
pub const FRETURN: u8 = 0xae;
pub const DRETURN: u8 = 0xaf;
pub const ARETURN: u8 = 0xb0;
pub const RETURN: u8 = 0xb1;
pub const GETSTATIC: u8 = 0xb2;
pub const PUTSTATIC: u8 = 0xb3;
pub const GETFIELD: u8 = 0xb4;
pub const PUTFIELD: u8 = 0xb5;
pub const INVOKEVIRTUAL: u8 = 0xb6;
pub const INVOKESPECIAL: u8 = 0xb7;
pub const INVOKESTATIC: u8 = 0xb8;
pub const INVOKEINTERFACE: u8 = 0xb9;
pub const NEW: u8 = 0xbb;
pub const NEWARRAY: u8 = 0xbc;
pub const ANEWARRAY: u8 = 0xbd;
pub const ARRAYLENGTH: u8 = 0xbe;
pub const ATHROW: u8 = 0xbf;
pub const CHECKCAST: u8 = 0xc0;
pub const INSTANCEOF: u8 = 0xc1;
pub const MULTIANEWARRAY: u8 = 0xc5;
pub const IFNULL: u8 = 0xc6;
pub const IFNULL_END: u8 = 0xc7;

/// Alias with a clearer name.
pub const IFNONNULL: u8 = IFNULL_END;

#[derive(Clone, Debug)]
pub enum Const {
    Int(i32),
    Float(f32),
    Long(i64),
    Double(f64),
    String(String),
    Class(String),
}

#[derive(Clone, Debug)]
pub enum Operand {
    None,
    I8(i8),
    U8(u8),
    I16(i16),
    Ldc(Const),
    Member {
        owner: String,
        name: String,
        desc: String,
        is_interface: bool,
    },
    ClassRef(String),
    Branch(u32),
    Iinc(u8, i8),
    InvokeInterface {
        owner: String,
        name: String,
        desc: String,
        count: u8,
    },
    MultiANewArray {
        desc: String,
        dims: u8,
    },
}

#[derive(Clone, Debug)]
pub enum Item {
    Label(u32),
    Ins { op: u8, operand: Operand },
}

#[derive(Clone, Debug, Default)]
pub struct CodeBuilder {
    items: Vec<Item>,
    next_label: u32,
}

impl CodeBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn new_label(&mut self) -> u32 {
        let id = self.next_label;
        self.next_label += 1;
        id
    }

    pub fn mark(&mut self, label: u32) {
        self.items.push(Item::Label(label));
    }

    pub fn op(&mut self, op: u8) {
        self.items.push(Item::Ins {
            op,
            operand: Operand::None,
        });
    }

    pub fn op_u8(&mut self, op: u8, value: u8) {
        self.items.push(Item::Ins {
            op,
            operand: Operand::U8(value),
        });
    }

    pub fn op_i8(&mut self, op: u8, value: i8) {
        self.items.push(Item::Ins {
            op,
            operand: Operand::I8(value),
        });
    }

    pub fn op_i16(&mut self, op: u8, value: i16) {
        self.items.push(Item::Ins {
            op,
            operand: Operand::I16(value),
        });
    }

    pub fn ldc(&mut self, constant: Const) {
        let op = match constant {
            Const::Long(_) | Const::Double(_) => LDC2_W,
            _ => LDC_W,
        };
        self.items.push(Item::Ins {
            op,
            operand: Operand::Ldc(constant),
        });
    }

    pub fn member(&mut self, op: u8, owner: &str, name: &str, desc: &str, is_interface: bool) {
        self.items.push(Item::Ins {
            op,
            operand: Operand::Member {
                owner: owner.to_owned(),
                name: name.to_owned(),
                desc: desc.to_owned(),
                is_interface,
            },
        });
    }

    pub fn invokeinterface(&mut self, owner: &str, name: &str, desc: &str, count: u8) {
        self.items.push(Item::Ins {
            op: INVOKEINTERFACE,
            operand: Operand::InvokeInterface {
                owner: owner.to_owned(),
                name: name.to_owned(),
                desc: desc.to_owned(),
                count,
            },
        });
    }

    pub fn class_ref(&mut self, op: u8, class: &str) {
        self.items.push(Item::Ins {
            op,
            operand: Operand::ClassRef(class.to_owned()),
        });
    }

    pub fn branch(&mut self, op: u8, label: u32) {
        self.items.push(Item::Ins {
            op,
            operand: Operand::Branch(label),
        });
    }

    pub fn iinc(&mut self, slot: u8, delta: i8) {
        self.items.push(Item::Ins {
            op: IINC,
            operand: Operand::Iinc(slot, delta),
        });
    }

    pub fn newarray(&mut self, atype: u8) {
        self.items.push(Item::Ins {
            op: NEWARRAY,
            operand: Operand::U8(atype),
        });
    }

    pub fn multianewarray(&mut self, desc: &str, dims: u8) {
        self.items.push(Item::Ins {
            op: MULTIANEWARRAY,
            operand: Operand::MultiANewArray {
                desc: desc.to_owned(),
                dims,
            },
        });
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Exception table entry, referring to labels in the code builder.
#[derive(Clone, Debug)]
pub struct ExceptionEntry {
    pub start: u32,
    pub end: u32,
    pub handler: u32,
    pub catch_type: Option<String>,
}

#[derive(Clone, Debug)]
pub struct FieldDef {
    pub access: u16,
    pub name: String,
    pub desc: String,
}

#[derive(Clone, Debug)]
pub struct MethodDef {
    pub access: u16,
    pub name: String,
    pub desc: String,
    pub max_locals: u16,
    pub code: CodeBuilder,
    pub exceptions: Vec<ExceptionEntry>,
}

#[derive(Clone, Debug, Default)]
pub struct ClassDef {
    pub version: u16,
    pub access: u16,
    pub name: String,
    pub super_name: String,
    pub interfaces: Vec<String>,
    pub fields: Vec<FieldDef>,
    pub methods: Vec<MethodDef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CpKey {
    Utf8(String),
    Integer(i32),
    Float(u32),
    Long(i64),
    Double(u64),
    Class(String),
    String(String),
    NameAndType(String, String),
    Fieldref(String, String, String),
    Methodref(String, String, String),
    InterfaceMethodref(String, String, String),
}

#[derive(Clone, Debug)]
enum CpEntry {
    Utf8(String),
    Integer(i32),
    Float(f32),
    Long(i64),
    Double(f64),
    Class(u16),
    String(u16),
    NameAndType(u16, u16),
    Fieldref(u16, u16),
    Methodref(u16, u16),
    InterfaceMethodref(u16, u16),
}

struct ConstantPool {
    entries: Vec<Option<CpEntry>>,
    map: HashMap<CpKey, u16>,
}

impl ConstantPool {
    fn new() -> Self {
        Self {
            entries: vec![None],
            map: HashMap::new(),
        }
    }

    fn insert(&mut self, key: CpKey, entry: CpEntry, wide: bool) -> u16 {
        if let Some(&index) = self.map.get(&key) {
            return index;
        }
        let index = self.entries.len() as u16;
        self.entries.push(Some(entry));
        if wide {
            self.entries.push(None);
        }
        self.map.insert(key, index);
        index
    }

    fn utf8(&mut self, text: &str) -> u16 {
        self.insert(
            CpKey::Utf8(text.to_owned()),
            CpEntry::Utf8(text.to_owned()),
            false,
        )
    }

    fn integer(&mut self, value: i32) -> u16 {
        self.insert(CpKey::Integer(value), CpEntry::Integer(value), false)
    }

    fn float(&mut self, value: f32) -> u16 {
        self.insert(CpKey::Float(value.to_bits()), CpEntry::Float(value), false)
    }

    fn long(&mut self, value: i64) -> u16 {
        self.insert(CpKey::Long(value), CpEntry::Long(value), true)
    }

    fn double(&mut self, value: f64) -> u16 {
        self.insert(CpKey::Double(value.to_bits()), CpEntry::Double(value), true)
    }

    fn class(&mut self, internal_name: &str) -> u16 {
        let name_index = self.utf8(internal_name);
        self.insert(
            CpKey::Class(internal_name.to_owned()),
            CpEntry::Class(name_index),
            false,
        )
    }

    fn string(&mut self, text: &str) -> u16 {
        let utf8 = self.utf8(text);
        self.insert(CpKey::String(text.to_owned()), CpEntry::String(utf8), false)
    }

    fn name_and_type(&mut self, name: &str, desc: &str) -> u16 {
        let name_index = self.utf8(name);
        let desc_index = self.utf8(desc);
        self.insert(
            CpKey::NameAndType(name.to_owned(), desc.to_owned()),
            CpEntry::NameAndType(name_index, desc_index),
            false,
        )
    }

    fn fieldref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
        let class_index = self.class(owner);
        let nat = self.name_and_type(name, desc);
        self.insert(
            CpKey::Fieldref(owner.to_owned(), name.to_owned(), desc.to_owned()),
            CpEntry::Fieldref(class_index, nat),
            false,
        )
    }

    fn methodref(&mut self, owner: &str, name: &str, desc: &str, interface: bool) -> u16 {
        let class_index = self.class(owner);
        let nat = self.name_and_type(name, desc);
        if interface {
            self.insert(
                CpKey::InterfaceMethodref(owner.to_owned(), name.to_owned(), desc.to_owned()),
                CpEntry::InterfaceMethodref(class_index, nat),
                false,
            )
        } else {
            self.insert(
                CpKey::Methodref(owner.to_owned(), name.to_owned(), desc.to_owned()),
                CpEntry::Methodref(class_index, nat),
                false,
            )
        }
    }
}

/// Verification type used by the stack map analysis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VType {
    Top,
    Int,
    Float,
    Long,
    Double,
    Null,
    UninitializedThis,
    /// An object class: internal name, or an array descriptor (`[I`).
    Object(String),
    /// Uninitialized object created at the given bytecode offset.
    Uninitialized(u32),
}

impl VType {
    fn is_ref(&self) -> bool {
        matches!(
            self,
            VType::Null | VType::Object(_) | VType::Uninitialized(_) | VType::UninitializedThis
        )
    }

    fn is_category2(&self) -> bool {
        matches!(self, VType::Long | VType::Double)
    }

    fn merge(&self, other: &VType) -> VType {
        if self == other {
            return self.clone();
        }
        if *self == VType::Null && other.is_ref() {
            return other.clone();
        }
        if *other == VType::Null && self.is_ref() {
            return self.clone();
        }
        if self.is_ref() && other.is_ref() {
            return VType::Object("java/lang/Object".to_owned());
        }
        VType::Top
    }
}

#[derive(Clone, Debug)]
struct Frame {
    locals: Vec<VType>,
    stack: Vec<VType>,
}

impl Frame {
    fn stack_slots(&self) -> usize {
        self.stack
            .iter()
            .map(|ty| if ty.is_category2() { 2 } else { 1 })
            .sum()
    }

    fn merge_from(&mut self, other: &Frame) -> bool {
        let mut changed = false;
        let local_count = self.locals.len().max(other.locals.len());
        if self.locals.len() < local_count {
            self.locals.resize(local_count, VType::Top);
        }
        for index in 0..local_count {
            let left = self.locals[index].clone();
            let right = other.locals.get(index).cloned().unwrap_or(VType::Top);
            let merged = left.merge(&right);
            if merged != self.locals[index] {
                self.locals[index] = merged;
                changed = true;
            }
        }
        if self.stack.len() != other.stack.len() {
            // Different stack depths must not meet; keep the longer shape so the
            // writer reports an error during verification-like checking.
            if other.stack.len() > self.stack.len() {
                self.stack = other.stack.clone();
                changed = true;
            }
            return changed;
        }
        for index in 0..self.stack.len() {
            let merged = self.stack[index].merge(&other.stack[index]);
            if merged != self.stack[index] {
                self.stack[index] = merged;
                changed = true;
            }
        }
        changed
    }
}

#[derive(Clone, Debug)]
struct Layout {
    /// Bytecode offset of each item.
    item_offsets: Vec<usize>,
    /// Bytecode offset of each label.
    labels: HashMap<u32, usize>,
    /// Bytecode offset of each instruction, in instruction order.
    inst_offsets: Vec<usize>,
    /// Index into `items` for each instruction.
    inst_items: Vec<usize>,
    code_len: usize,
}

fn inst_size(op: u8, operand: &Operand) -> usize {
    match operand {
        Operand::None => 1,
        Operand::I8(_) | Operand::U8(_) | Operand::ClassRef(_) if op == NEWARRAY => 2,
        Operand::I8(_) | Operand::U8(_) => 2,
        Operand::I16(_) | Operand::ClassRef(_) => 3,
        Operand::Ldc(_) => 3,
        Operand::Member { .. } => 3,
        Operand::Branch(_) => 3,
        Operand::Iinc(_, _) => 3,
        Operand::InvokeInterface { .. } => 5,
        Operand::MultiANewArray { .. } => 4,
    }
}

fn layout_code(code: &CodeBuilder) -> Result<Layout, String> {
    let mut item_offsets = Vec::with_capacity(code.items.len());
    let mut labels = HashMap::new();
    let mut inst_offsets = Vec::new();
    let mut inst_items = Vec::new();
    let mut offset = 0usize;
    for (item_index, item) in code.items.iter().enumerate() {
        item_offsets.push(offset);
        match item {
            Item::Label(id) => {
                labels.insert(*id, offset);
            }
            Item::Ins { op, operand } => {
                inst_offsets.push(offset);
                inst_items.push(item_index);
                offset += inst_size(*op, operand);
            }
        }
    }
    if offset > 0xffff {
        return Err("generated method is too large".to_owned());
    }
    Ok(Layout {
        item_offsets,
        labels,
        inst_offsets,
        inst_items,
        code_len: offset,
    })
}

fn parse_method_desc(desc: &str) -> (Vec<String>, String) {
    let bytes = desc.as_bytes();
    let mut params = Vec::new();
    let mut i = 1usize;
    while i < bytes.len() && bytes[i] != b')' {
        let start = i;
        while i < bytes.len() && bytes[i] == b'[' {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'L' {
            while i < bytes.len() && bytes[i] != b';' {
                i += 1;
            }
            i += 1;
        } else {
            i += 1;
        }
        params.push(desc[start..i.min(desc.len())].to_owned());
    }
    let ret = if i < desc.len() {
        desc[i + 1..].to_owned()
    } else {
        "V".to_owned()
    };
    (params, ret)
}

fn vtype_from_desc(desc: &str) -> VType {
    match desc.as_bytes().first().copied() {
        Some(b'Z') | Some(b'B') | Some(b'C') | Some(b'S') | Some(b'I') => VType::Int,
        Some(b'J') => VType::Long,
        Some(b'F') => VType::Float,
        Some(b'D') => VType::Double,
        Some(b'V') => VType::Top,
        Some(b'L') => VType::Object(desc[1..desc.len() - 1].to_owned()),
        Some(b'[') => VType::Object(desc.to_owned()),
        _ => VType::Object("java/lang/Object".to_owned()),
    }
}

fn slot_size(ty: &VType) -> usize {
    if ty.is_category2() { 2 } else { 1 }
}

struct Analysis {
    frames: HashMap<usize, Frame>,
    entry_points: Vec<usize>,
    max_stack: usize,
    label_offsets: HashMap<u32, usize>,
}

fn is_branch(op: u8) -> bool {
    matches!(
        op,
        IFEQ | IFNE
            | IFLT
            | IFGE
            | IFGT
            | IFLE
            | IF_ICMPEQ
            | IF_ICMPNE
            | IF_ICMPLT
            | IF_ICMPGE
            | IF_ICMPGT
            | IF_ICMPLE
            | IF_ACMPEQ
            | IF_ACMPNE
            | GOTO
            | IFNULL
            | IFNONNULL
    )
}

fn is_unconditional(op: u8) -> bool {
    matches!(
        op,
        GOTO | IRETURN | LRETURN | FRETURN | DRETURN | ARETURN | RETURN | ATHROW
    )
}

fn analyze_method(method: &MethodDef, layout: &Layout) -> Result<Analysis, String> {
    let (params, ret) = parse_method_desc(&method.desc);
    let is_static = method.access & ACC_STATIC != 0;
    let is_ctor = method.name == "<init>";
    let mut initial_locals = vec![VType::Top; method.max_locals as usize];
    let mut slot = 0usize;
    if !is_static {
        if initial_locals.is_empty() {
            return Err("generated method needs a local for 'this'".to_owned());
        }
        if is_ctor {
            initial_locals[0] = VType::UninitializedThis;
        } else {
            // Filled by the caller-provided this type hook below.
            initial_locals[0] = VType::Object(String::new());
        }
        slot = 1;
    }
    for param in &params {
        let ty = vtype_from_desc(param);
        if slot >= initial_locals.len() {
            return Err("generated method argument exceeds max_locals".to_owned());
        }
        initial_locals[slot] = ty.clone();
        slot += 1;
        if ty.is_category2() {
            if slot >= initial_locals.len() {
                initial_locals.resize(slot + 1, VType::Top);
            }
            initial_locals[slot] = VType::Top;
            slot += 1;
        }
    }
    let _ = ret;
    let mut frames: HashMap<usize, Frame> = HashMap::new();
    let mut worklist: Vec<usize> = Vec::new();
    if layout.inst_offsets.is_empty() {
        return Ok(Analysis {
            frames,
            entry_points: Vec::new(),
            max_stack: 0,
            label_offsets: layout.labels.clone(),
        });
    }
    let mut initial = Frame {
        locals: initial_locals,
        stack: Vec::new(),
    };
    // The caller patches slot 0 for non-constructors after analysis through
    // `this_type`; we keep a marker object name resolved in `this_type`.
    if !is_static && !is_ctor {
        initial.locals[0] = VType::Object("__this__".to_owned());
    }
    frames.insert(0, initial.clone());
    worklist.push(0);
    let offset_to_index: HashMap<usize, usize> = layout
        .inst_offsets
        .iter()
        .enumerate()
        .map(|(index, offset)| (*offset, index))
        .collect();
    // Exception handler target labels to instruction offsets.
    let exceptions: Vec<(usize, usize, usize, Option<String>)> = method
        .exceptions
        .iter()
        .filter_map(|entry| {
            let start = *layout.labels.get(&entry.start)?;
            let end = *layout.labels.get(&entry.end)?;
            let handler = *layout.labels.get(&entry.handler)?;
            Some((start, end, handler, entry.catch_type.clone()))
        })
        .collect();
    let mut entry_points: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let mut max_stack = 0usize;
    let mut iterations = 0usize;
    while let Some(offset) = worklist.pop() {
        iterations += 1;
        if iterations > 200_000 {
            return Err("generated method control flow did not converge".to_owned());
        }
        let Some(&inst_index) = offset_to_index.get(&offset) else {
            return Err("branch target does not start an instruction".to_owned());
        };
        let item_index = layout.inst_items[inst_index];
        let Item::Ins { op, operand } = &method.code.items[item_index] else {
            unreachable!();
        };
        let frame = frames[&offset].clone();
        max_stack = max_stack.max(frame.stack_slots());
        let next_offset = if inst_index + 1 < layout.inst_offsets.len() {
            Some(layout.inst_offsets[inst_index + 1])
        } else {
            None
        };
        let mut out = frame.clone();
        let mut fallthrough = true;
        let mut branch_target: Option<usize> = None;
        apply_instruction(
            method,
            op,
            operand,
            &layout.labels,
            &mut out,
            &mut fallthrough,
            &mut branch_target,
            next_offset,
            offset as u32,
        )?;
        max_stack = max_stack.max(out.stack_slots());
        // Exception edges from every protected instruction.
        for (start, end, handler, catch) in &exceptions {
            if offset >= *start && offset < *end {
                let catch_type = catch
                    .clone()
                    .unwrap_or_else(|| "java/lang/Throwable".to_owned());
                let handler_frame = Frame {
                    locals: frame.locals.clone(),
                    stack: vec![VType::Object(catch_type)],
                };
                entry_points.insert(*handler);
                merge_into(&mut frames, &mut worklist, *handler, handler_frame);
            }
        }
        if let Some(target) = branch_target {
            entry_points.insert(target);
            merge_into(&mut frames, &mut worklist, target, out.clone());
        }
        if fallthrough && !is_unconditional(*op) {
            if let Some(next) = next_offset {
                merge_into(&mut frames, &mut worklist, next, out);
            }
        }
    }
    // All branch targets and handlers that were reached are entry points.
    Ok(Analysis {
        frames,
        entry_points: entry_points.into_iter().collect(),
        max_stack,
        label_offsets: layout.labels.clone(),
    })
}

fn merge_into(
    frames: &mut HashMap<usize, Frame>,
    worklist: &mut Vec<usize>,
    offset: usize,
    incoming: Frame,
) {
    if let Some(existing) = frames.get_mut(&offset) {
        if existing.merge_from(&incoming) {
            worklist.push(offset);
        }
    } else {
        frames.insert(offset, incoming);
        worklist.push(offset);
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_instruction(
    method: &MethodDef,
    op: &u8,
    operand: &Operand,
    labels: &HashMap<u32, usize>,
    frame: &mut Frame,
    fallthrough: &mut bool,
    branch_target: &mut Option<usize>,
    next_offset: Option<usize>,
    current_offset: u32,
) -> Result<(), String> {
    let pop = |frame: &mut Frame, n: usize| -> Result<Vec<VType>, String> {
        if frame.stack.len() < n {
            return Err(format!(
                "generated bytecode underflow in {} at opcode 0x{op:02x}",
                method.name
            ));
        }
        let at = frame.stack.len() - n;
        Ok(frame.stack.drain(at..).collect())
    };
    let push = |frame: &mut Frame, ty: VType| frame.stack.push(ty);
    let load = |frame: &Frame, slot: usize| -> Result<VType, String> {
        frame
            .locals
            .get(slot)
            .cloned()
            .ok_or_else(|| "generated bytecode reads an invalid local".to_owned())
    };
    let store = |frame: &mut Frame, slot: usize, ty: VType| -> Result<(), String> {
        if slot >= frame.locals.len() {
            return Err("generated bytecode writes beyond max_locals".to_owned());
        }
        if ty.is_category2() {
            if slot + 1 >= frame.locals.len() {
                return Err("generated bytecode writes a wide local beyond max_locals".to_owned());
            }
            frame.locals[slot] = ty;
            frame.locals[slot + 1] = VType::Top;
        } else {
            frame.locals[slot] = ty;
            if slot > 0 && matches!(frame.locals[slot - 1], VType::Long | VType::Double) {
                frame.locals[slot - 1] = VType::Top;
            }
        }
        Ok(())
    };
    match *op {
        NOP => {}
        ACONST_NULL => push(frame, VType::Null),
        ICONST_M1..=ICONST_5 | BIPUSH | SIPUSH => push(frame, VType::Int),
        LCONST_0 | LCONST_1 => push(frame, VType::Long),
        FCONST_0..=FCONST_2 => push(frame, VType::Float),
        DCONST_0 | DCONST_1 => push(frame, VType::Double),
        LDC_W | LDC2_W | LDC => {
            let Operand::Ldc(constant) = operand else {
                return Err("malformed ldc".to_owned());
            };
            let ty = match constant {
                Const::Int(_) => VType::Int,
                Const::Float(_) => VType::Float,
                Const::Long(_) => VType::Long,
                Const::Double(_) => VType::Double,
                Const::String(_) => VType::Object("java/lang/String".to_owned()),
                Const::Class(_) => VType::Object("java/lang/Class".to_owned()),
            };
            push(frame, ty);
        }
        ILOAD | ILOAD_0..=ILOAD_3 => {
            let slot = if *op == ILOAD {
                match operand {
                    Operand::U8(v) => *v as usize,
                    _ => return Err("malformed iload".to_owned()),
                }
            } else {
                (*op - ILOAD_0) as usize
            };
            let loaded = load(frame, slot)?;
            push(frame, loaded);
        }
        LLOAD | LLOAD_0..=LLOAD_3 => {
            let slot = if *op == LLOAD {
                match operand {
                    Operand::U8(v) => *v as usize,
                    _ => return Err("malformed lload".to_owned()),
                }
            } else {
                (*op - LLOAD_0) as usize
            };
            let loaded = load(frame, slot)?;
            push(frame, loaded);
        }
        FLOAD | FLOAD_0..=FLOAD_3 => {
            let slot = if *op == FLOAD {
                match operand {
                    Operand::U8(v) => *v as usize,
                    _ => return Err("malformed fload".to_owned()),
                }
            } else {
                (*op - FLOAD_0) as usize
            };
            let loaded = load(frame, slot)?;
            push(frame, loaded);
        }
        DLOAD | DLOAD_0..=DLOAD_3 => {
            let slot = if *op == DLOAD {
                match operand {
                    Operand::U8(v) => *v as usize,
                    _ => return Err("malformed dload".to_owned()),
                }
            } else {
                (*op - DLOAD_0) as usize
            };
            let loaded = load(frame, slot)?;
            push(frame, loaded);
        }
        ALOAD | ALOAD_0..=ALOAD_3 => {
            let slot = if *op == ALOAD {
                match operand {
                    Operand::U8(v) => *v as usize,
                    _ => return Err("malformed aload".to_owned()),
                }
            } else {
                (*op - ALOAD_0) as usize
            };
            let loaded = load(frame, slot)?;
            push(frame, loaded);
        }
        IALOAD | BALOAD | CALOAD | SALOAD => {
            pop(frame, 2)?;
            push(frame, VType::Int);
        }
        LALOAD => {
            pop(frame, 2)?;
            push(frame, VType::Long);
        }
        FALOAD => {
            pop(frame, 2)?;
            push(frame, VType::Float);
        }
        DALOAD => {
            pop(frame, 2)?;
            push(frame, VType::Double);
        }
        AALOAD => {
            let values = pop(frame, 2)?;
            let element = match values.first() {
                Some(VType::Object(desc)) if desc.starts_with('[') => {
                    let elem = &desc[1..];
                    if elem.starts_with('L') && elem.ends_with(';') {
                        VType::Object(elem[1..elem.len() - 1].to_owned())
                    } else if elem.starts_with('[') {
                        VType::Object(elem.to_owned())
                    } else {
                        VType::Object("java/lang/Object".to_owned())
                    }
                }
                _ => VType::Null,
            };
            push(frame, element);
        }
        ISTORE | ISTORE_0..=ISTORE_3 => {
            let slot = if *op == ISTORE {
                match operand {
                    Operand::U8(v) => *v as usize,
                    _ => return Err("malformed istore".to_owned()),
                }
            } else {
                (*op - ISTORE_0) as usize
            };
            let value = pop(frame, 1)?;
            store(frame, slot, value[0].clone())?;
        }
        LSTORE | LSTORE_0..=LSTORE_3 => {
            let slot = if *op == LSTORE {
                match operand {
                    Operand::U8(v) => *v as usize,
                    _ => return Err("malformed lstore".to_owned()),
                }
            } else {
                (*op - LSTORE_0) as usize
            };
            let value = pop(frame, 1)?;
            store(frame, slot, value[0].clone())?;
        }
        FSTORE | FSTORE_0..=FSTORE_3 => {
            let slot = if *op == FSTORE {
                match operand {
                    Operand::U8(v) => *v as usize,
                    _ => return Err("malformed fstore".to_owned()),
                }
            } else {
                (*op - FSTORE_0) as usize
            };
            let value = pop(frame, 1)?;
            store(frame, slot, value[0].clone())?;
        }
        DSTORE | DSTORE_0..=DSTORE_3 => {
            let slot = if *op == DSTORE {
                match operand {
                    Operand::U8(v) => *v as usize,
                    _ => return Err("malformed dstore".to_owned()),
                }
            } else {
                (*op - DSTORE_0) as usize
            };
            let value = pop(frame, 1)?;
            store(frame, slot, value[0].clone())?;
        }
        ASTORE | ASTORE_0..=ASTORE_3 => {
            let slot = if *op == ASTORE {
                match operand {
                    Operand::U8(v) => *v as usize,
                    _ => return Err("malformed astore".to_owned()),
                }
            } else {
                (*op - ASTORE_0) as usize
            };
            let value = pop(frame, 1)?;
            store(frame, slot, value[0].clone())?;
        }
        IASTORE | LASTORE | FASTORE | DASTORE | AASTORE | BASTORE | CASTORE | SASTORE => {
            pop(frame, 3)?;
        }
        POP => {
            pop(frame, 1)?;
        }
        POP2 => {
            // Either one category-2 value or two category-1 values.
            if let Some(last) = frame.stack.last().cloned() {
                if last.is_category2() {
                    pop(frame, 1)?;
                } else {
                    pop(frame, 2)?;
                }
            }
        }
        DUP => {
            let values = pop(frame, 1)?;
            push(frame, values[0].clone());
            push(frame, values[0].clone());
        }
        DUP_X1 => {
            let values = pop(frame, 2)?;
            push(frame, values[1].clone());
            push(frame, values[0].clone());
            push(frame, values[1].clone());
        }
        DUP_X2 => {
            let values = pop(frame, 3)?;
            push(frame, values[2].clone());
            push(frame, values[0].clone());
            push(frame, values[1].clone());
            push(frame, values[2].clone());
        }
        DUP2 => {
            if frame.stack.last().is_some_and(|value| value.is_category2()) {
                let values = pop(frame, 1)?;
                push(frame, values[0].clone());
                push(frame, values[0].clone());
            } else {
                let values = pop(frame, 2)?;
                push(frame, values[0].clone());
                push(frame, values[1].clone());
                push(frame, values[0].clone());
                push(frame, values[1].clone());
            }
        }
        SWAP => {
            let values = pop(frame, 2)?;
            push(frame, values[1].clone());
            push(frame, values[0].clone());
        }
        IADD | ISUB | IMUL | IDIV | IREM | ISHL | ISHR | IUSHR | IAND | IOR | IXOR => {
            pop(frame, 2)?;
            push(frame, VType::Int);
        }
        LADD | LSUB | LMUL | LDIV | LREM | LAND | LOR | LXOR | LSHL | LSHR | LUSHR => {
            let is_shift = matches!(*op, LSHL | LSHR | LUSHR);
            if is_shift {
                let right = pop(frame, 1)?;
                let left = pop(frame, 1)?;
                push(frame, left[0].clone());
                let _ = right;
            } else {
                pop(frame, 2)?;
                push(frame, VType::Long);
            }
        }
        FADD | FSUB | FMUL | FDIV | FREM => {
            pop(frame, 2)?;
            push(frame, VType::Float);
        }
        DADD | DSUB | DMUL | DDIV | DREM => {
            pop(frame, 2)?;
            push(frame, VType::Double);
        }
        FNEG => {
            pop(frame, 1)?;
            push(frame, VType::Float);
        }
        DNEG => {
            pop(frame, 1)?;
            push(frame, VType::Double);
        }
        INEG => {
            pop(frame, 1)?;
            push(frame, VType::Int);
        }
        I2B | I2C | I2S => {
            pop(frame, 1)?;
            push(frame, VType::Int);
        }
        LNEG => {
            pop(frame, 1)?;
            push(frame, VType::Long);
        }
        IINC => {}
        I2L => {
            pop(frame, 1)?;
            push(frame, VType::Long);
        }
        I2F => {
            pop(frame, 1)?;
            push(frame, VType::Float);
        }
        I2D => {
            pop(frame, 1)?;
            push(frame, VType::Double);
        }
        L2I => {
            pop(frame, 1)?;
            push(frame, VType::Int);
        }
        L2F => {
            pop(frame, 1)?;
            push(frame, VType::Float);
        }
        L2D => {
            pop(frame, 1)?;
            push(frame, VType::Double);
        }
        F2I => {
            pop(frame, 1)?;
            push(frame, VType::Int);
        }
        F2L => {
            pop(frame, 1)?;
            push(frame, VType::Long);
        }
        F2D => {
            pop(frame, 1)?;
            push(frame, VType::Double);
        }
        D2I => {
            pop(frame, 1)?;
            push(frame, VType::Int);
        }
        D2L => {
            pop(frame, 1)?;
            push(frame, VType::Long);
        }
        D2F => {
            pop(frame, 1)?;
            push(frame, VType::Float);
        }
        LCMP | FCMPL | FCMPG | DCMPL | DCMPG => {
            pop(frame, 2)?;
            push(frame, VType::Int);
        }
        IFEQ | IFNE | IFLT | IFGE | IFGT | IFLE | IFNULL | IFNONNULL => {
            pop(frame, 1)?;
            if let Operand::Branch(label) = operand {
                *branch_target = Some(*labels.get(label).ok_or("unknown branch label")?);
            }
        }
        IF_ICMPEQ | IF_ICMPNE | IF_ICMPLT | IF_ICMPGE | IF_ICMPGT | IF_ICMPLE | IF_ACMPEQ
        | IF_ACMPNE => {
            pop(frame, 2)?;
            if let Operand::Branch(label) = operand {
                *branch_target = Some(*labels.get(label).ok_or("unknown branch label")?);
            }
        }
        GOTO => {
            *fallthrough = false;
            if let Operand::Branch(label) = operand {
                *branch_target = Some(*labels.get(label).ok_or("unknown branch label")?);
            }
        }
        IRETURN | LRETURN | FRETURN | DRETURN | ARETURN | RETURN => {
            if *op != RETURN {
                pop(frame, 1)?;
            }
            *fallthrough = false;
        }
        ATHROW => {
            pop(frame, 1)?;
            *fallthrough = false;
        }
        GETSTATIC => {
            let Operand::Member { desc, .. } = operand else {
                return Err("malformed getstatic".to_owned());
            };
            push(frame, vtype_from_desc(desc));
        }
        PUTSTATIC => {
            pop(frame, 1)?;
        }
        GETFIELD => {
            pop(frame, 1)?;
            let Operand::Member { desc, .. } = operand else {
                return Err("malformed getfield".to_owned());
            };
            push(frame, vtype_from_desc(desc));
        }
        PUTFIELD => {
            pop(frame, 2)?;
        }
        INVOKEVIRTUAL | INVOKESPECIAL | INVOKESTATIC | INVOKEINTERFACE => {
            let (owner, name, desc, is_static) = match operand {
                Operand::Member {
                    owner, name, desc, ..
                } => (
                    owner.clone(),
                    name.clone(),
                    desc.clone(),
                    *op == INVOKESTATIC,
                ),
                Operand::InvokeInterface {
                    owner, name, desc, ..
                } => (owner.clone(), name.clone(), desc.clone(), false),
                _ => return Err("malformed invoke".to_owned()),
            };
            let (params, ret) = parse_method_desc(&desc);
            let mut args = Vec::new();
            for param in &params {
                args.push(vtype_from_desc(param));
            }
            let popped = pop(frame, args.len())?;
            let _ = popped;
            let mut receiver = None;
            if !is_static {
                let values = pop(frame, 1)?;
                receiver = Some(values[0].clone());
            }
            if *op == INVOKESPECIAL && name == "<init>" {
                let receiver_ty = receiver.clone().unwrap_or(VType::Top);
                match receiver_ty {
                    VType::Uninitialized(new_offset) => {
                        replace_uninitialized(
                            frame,
                            VType::Uninitialized(new_offset),
                            &VType::Object(owner.clone()),
                        );
                    }
                    VType::UninitializedThis => {
                        replace_uninitialized(
                            frame,
                            VType::UninitializedThis,
                            &VType::Object("__this__".to_owned()),
                        );
                    }
                    _ => {}
                }
            }
            if ret != "V" {
                push(frame, vtype_from_desc(&ret));
            }
            let _ = next_offset;
        }
        NEW => {
            let Operand::ClassRef(class) = operand else {
                return Err("malformed new".to_owned());
            };
            let _ = class;
            push(frame, VType::Uninitialized(current_offset));
        }
        NEWARRAY => {
            let Operand::U8(atype) = operand else {
                return Err("malformed newarray".to_owned());
            };
            pop(frame, 1)?;
            let desc = match atype {
                4 => "[Z",
                5 => "[C",
                6 => "[F",
                7 => "[D",
                8 => "[B",
                9 => "[S",
                10 => "[I",
                11 => "[J",
                _ => "[I",
            };
            push(frame, VType::Object(desc.to_owned()));
        }
        ANEWARRAY => {
            let Operand::ClassRef(class) = operand else {
                return Err("malformed anewarray".to_owned());
            };
            pop(frame, 1)?;
            let desc = if class.starts_with('[') {
                format!("[{class}")
            } else {
                format!("[L{class};")
            };
            push(frame, VType::Object(desc));
        }
        ARRAYLENGTH => {
            pop(frame, 1)?;
            push(frame, VType::Int);
        }
        CHECKCAST => {
            let Operand::ClassRef(class) = operand else {
                return Err("malformed checkcast".to_owned());
            };
            pop(frame, 1)?;
            push(frame, VType::Object(class.clone()));
        }
        INSTANCEOF => {
            pop(frame, 1)?;
            push(frame, VType::Int);
        }
        MULTIANEWARRAY => {
            let Operand::MultiANewArray { desc, dims } = operand else {
                return Err("malformed multianewarray".to_owned());
            };
            pop(frame, *dims as usize)?;
            push(frame, VType::Object(desc.clone()));
        }
        _ => return Err(format!("unsupported generated opcode 0x{op:02x}")),
    }
    Ok(())
}

fn replace_uninitialized(frame: &mut Frame, from: VType, to: &VType) {
    for local in &mut frame.locals {
        if *local == from {
            *local = to.clone();
        }
    }
    for stack in &mut frame.stack {
        if *stack == from {
            *stack = to.clone();
        }
    }
}

fn write_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn write_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn encode_modified_utf8(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for ch in text.encode_utf16() {
        if ch == 0 {
            out.push(0xc0);
            out.push(0x80);
        } else if ch <= 0x7f {
            out.push(ch as u8);
        } else if ch <= 0x7ff {
            out.push(0xc0 | ((ch >> 6) as u8));
            out.push(0x80 | ((ch & 0x3f) as u8));
        } else {
            out.push(0xe0 | ((ch >> 12) as u8));
            out.push(0x80 | (((ch >> 6) & 0x3f) as u8));
            out.push(0x80 | ((ch & 0x3f) as u8));
        }
    }
    out
}

fn encode_verification_type(
    out: &mut Vec<u8>,
    ty: &VType,
    cp: &mut ConstantPool,
    this_type: &str,
) -> Result<(), String> {
    match ty {
        VType::Top => out.push(0),
        VType::Int => out.push(1),
        VType::Float => out.push(2),
        VType::Double => out.push(3),
        VType::Long => out.push(4),
        VType::Null => out.push(5),
        VType::UninitializedThis => out.push(6),
        VType::Object(name) => {
            let name = if name == "__this__" {
                this_type
            } else {
                name.as_str()
            };
            out.push(7);
            let index = cp.class(name);
            write_u16(out, index);
        }
        VType::Uninitialized(offset) => {
            out.push(8);
            write_u16(out, *offset as u16);
        }
    }
    Ok(())
}

fn encode_locals(
    out: &mut Vec<u8>,
    locals: &[VType],
    cp: &mut ConstantPool,
    this_type: &str,
) -> Result<(), String> {
    // Long and double occupy two local slots but one stack map entry.
    let mut encoded: Vec<VType> = Vec::new();
    let mut index = 0usize;
    while index < locals.len() {
        let ty = locals[index].clone();
        match ty {
            VType::Long | VType::Double => {
                encoded.push(ty);
                index += 2;
            }
            VType::Top => {
                // Skip the implicit second slot of a previous wide type.
                if index > 0 && matches!(locals[index - 1], VType::Long | VType::Double) {
                    index += 1;
                    continue;
                }
                encoded.push(VType::Top);
                index += 1;
            }
            other => {
                encoded.push(other);
                index += 1;
            }
        }
    }
    // Trim trailing Top entries.
    while matches!(encoded.last(), Some(VType::Top)) {
        encoded.pop();
    }
    write_u16(out, encoded.len() as u16);
    for ty in &encoded {
        encode_verification_type(out, ty, cp, this_type)?;
    }
    Ok(())
}

fn encode_code(
    method: &MethodDef,
    layout: &Layout,
    analysis: &Analysis,
    this_type: &str,
    cp: &mut ConstantPool,
) -> Result<Vec<u8>, String> {
    let mut code_bytes = Vec::new();
    let mut label_to_item: HashMap<u32, usize> = HashMap::new();
    for (item_index, item) in method.code.items.iter().enumerate() {
        if let Item::Label(id) = item {
            label_to_item.insert(*id, item_index);
        }
    }
    for (item_index, item) in method.code.items.iter().enumerate() {
        let Item::Ins { op, operand } = item else {
            continue;
        };
        let offset = layout.item_offsets[item_index];
        let write_branch = |target_label: u32, out: &mut Vec<u8>| -> Result<(), String> {
            let target = *layout
                .labels
                .get(&target_label)
                .ok_or("unknown branch label")?;
            let delta = target as isize - offset as isize;
            if !(-32768..=32767).contains(&delta) {
                return Err("generated branch offset is out of range".to_owned());
            }
            write_u16(out, delta as i16 as u16);
            Ok(())
        };
        match operand {
            Operand::None => code_bytes.push(*op),
            Operand::I8(v) => {
                code_bytes.push(*op);
                code_bytes.push(*v as u8);
            }
            Operand::U8(v) => {
                code_bytes.push(*op);
                code_bytes.push(*v);
            }
            Operand::I16(v) => {
                code_bytes.push(*op);
                write_u16(&mut code_bytes, *v as u16);
            }
            Operand::Ldc(constant) => {
                let index = match constant {
                    Const::Int(v) => cp.integer(*v),
                    Const::Float(v) => cp.float(*v),
                    Const::Long(v) => cp.long(*v),
                    Const::Double(v) => cp.double(*v),
                    Const::String(v) => cp.string(v),
                    Const::Class(v) => cp.class(v),
                };
                code_bytes.push(*op);
                write_u16(&mut code_bytes, index);
            }
            Operand::Member {
                owner,
                name,
                desc,
                is_interface,
            } => {
                code_bytes.push(*op);
                let index = match *op {
                    GETSTATIC | PUTSTATIC | GETFIELD | PUTFIELD => cp.fieldref(owner, name, desc),
                    INVOKEVIRTUAL | INVOKESPECIAL | INVOKESTATIC => {
                        cp.methodref(owner, name, desc, *is_interface)
                    }
                    _ => return Err("malformed member instruction".to_owned()),
                };
                write_u16(&mut code_bytes, index);
            }
            Operand::ClassRef(class) => {
                code_bytes.push(*op);
                let index = cp.class(class);
                write_u16(&mut code_bytes, index);
            }
            Operand::Branch(label) => {
                code_bytes.push(*op);
                write_branch(*label, &mut code_bytes)?;
            }
            Operand::Iinc(slot, delta) => {
                code_bytes.push(IINC);
                code_bytes.push(*slot);
                code_bytes.push(*delta as u8);
            }
            Operand::InvokeInterface {
                owner,
                name,
                desc,
                count,
            } => {
                code_bytes.push(INVOKEINTERFACE);
                let index = cp.methodref(owner, name, desc, true);
                write_u16(&mut code_bytes, index);
                code_bytes.push(*count);
                code_bytes.push(0);
            }
            Operand::MultiANewArray { desc, dims } => {
                code_bytes.push(MULTIANEWARRAY);
                let index = cp.class(desc);
                write_u16(&mut code_bytes, index);
                code_bytes.push(*dims);
            }
        }
    }
    let _ = label_to_item;
    // Build code attribute body.
    let mut attr = Vec::new();
    write_u16(&mut attr, analysis.max_stack as u16);
    write_u16(&mut attr, method.max_locals);
    write_u32(&mut attr, code_bytes.len() as u32);
    attr.extend_from_slice(&code_bytes);
    // Exception table (empty protected ranges are omitted).
    let mut valid_exceptions = Vec::new();
    for entry in &method.exceptions {
        let start_offset = *layout
            .labels
            .get(&entry.start)
            .ok_or("unknown exception start label")?;
        let end_offset = *layout
            .labels
            .get(&entry.end)
            .ok_or("unknown exception end label")?;
        if start_offset >= end_offset {
            continue;
        }
        let handler = *layout
            .labels
            .get(&entry.handler)
            .ok_or("unknown exception handler label")? as u16;
        valid_exceptions.push((
            start_offset as u16,
            end_offset as u16,
            handler,
            &entry.catch_type,
        ));
    }
    write_u16(&mut attr, valid_exceptions.len() as u16);
    for (start, end, handler, catch_type) in valid_exceptions {
        write_u16(&mut attr, start);
        write_u16(&mut attr, end);
        write_u16(&mut attr, handler);
        let catch_index = match catch_type {
            Some(class) => cp.class(class),
            None => 0,
        };
        write_u16(&mut attr, catch_index);
    }
    // StackMapTable for reachable entry points.
    let mut frames = Vec::new();
    for offset in &analysis.entry_points {
        if *offset == 0 {
            continue;
        }
        let Some(frame) = analysis.frames.get(offset) else {
            continue;
        };
        if !layout.inst_offsets.contains(offset) {
            continue;
        }
        frames.push((*offset, frame));
    }
    if !frames.is_empty() {
        let mut stack_map = Vec::new();
        write_u16(&mut stack_map, frames.len() as u16);
        let mut previous = None::<usize>;
        for (offset, frame) in frames {
            let delta = match previous {
                Some(prev) => offset.saturating_sub(prev + 1),
                None => offset,
            };
            stack_map.push(255); // full_frame
            write_u16(&mut stack_map, delta as u16);
            encode_locals(&mut stack_map, &frame.locals, cp, this_type)?;
            write_u16(&mut stack_map, frame.stack.len() as u16);
            for ty in &frame.stack {
                encode_verification_type(&mut stack_map, ty, cp, this_type)?;
            }
            previous = Some(offset);
        }
        let mut attr_with_map = attr;
        let name = cp.utf8("StackMapTable");
        write_u16(&mut attr_with_map, 1);
        write_u16(&mut attr_with_map, name);
        write_u32(&mut attr_with_map, stack_map.len() as u32);
        attr_with_map.extend_from_slice(&stack_map);
        return Ok(attr_with_map);
    }
    // No stack map entries.
    write_u16(&mut attr, 0);
    Ok(attr)
}

impl ClassDef {
    pub fn new(name: &str, super_name: &str, interfaces: &[&str], access: u16) -> Self {
        Self {
            version: 52,
            access,
            name: name.to_owned(),
            super_name: super_name.to_owned(),
            interfaces: interfaces.iter().map(|s| (*s).to_owned()).collect(),
            fields: Vec::new(),
            methods: Vec::new(),
        }
    }

    pub fn add_field(&mut self, access: u16, name: &str, desc: &str) {
        self.fields.push(FieldDef {
            access,
            name: name.to_owned(),
            desc: desc.to_owned(),
        });
    }

    pub fn add_method(&mut self, mut method: MethodDef) {
        if method.max_locals == 0 {
            method.max_locals = 1;
        }
        self.methods.push(method);
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        let mut cp = ConstantPool::new();
        let this_class = cp.class(&self.name);
        let super_class = cp.class(&self.super_name);
        let mut interface_indices = Vec::new();
        for interface in &self.interfaces {
            interface_indices.push(cp.class(interface));
        }
        let mut field_entries = Vec::new();
        for field in &self.fields {
            let name = cp.utf8(&field.name);
            let desc = cp.utf8(&field.desc);
            field_entries.push((field.access, name, desc));
        }
        let mut method_entries = Vec::new();
        for method in &self.methods {
            let layout = layout_code(&method.code)?;
            let analysis = analyze_method(method, &layout)?;
            let code_attr = encode_code(method, &layout, &analysis, &self.name, &mut cp)?;
            let name = cp.utf8(&method.name);
            let desc = cp.utf8(&method.desc);
            let code_name = cp.utf8("Code");
            method_entries.push((method.access, name, desc, code_name, code_attr));
        }
        let mut out = Vec::new();
        write_u32(&mut out, 0xcafebabe);
        write_u16(&mut out, 0);
        write_u16(&mut out, self.version);
        // Constant pool.
        let mut pool = Vec::new();
        write_u16(&mut pool, (cp.entries.len()) as u16);
        for entry in cp.entries.iter().skip(1) {
            let Some(entry) = entry else {
                continue;
            };
            match entry {
                CpEntry::Utf8(text) => {
                    pool.push(1);
                    let bytes = encode_modified_utf8(text);
                    write_u16(&mut pool, bytes.len() as u16);
                    pool.extend_from_slice(&bytes);
                }
                CpEntry::Integer(value) => {
                    pool.push(3);
                    pool.extend_from_slice(&value.to_be_bytes());
                }
                CpEntry::Float(value) => {
                    pool.push(4);
                    pool.extend_from_slice(&value.to_bits().to_be_bytes());
                }
                CpEntry::Long(value) => {
                    pool.push(5);
                    pool.extend_from_slice(&value.to_be_bytes());
                }
                CpEntry::Double(value) => {
                    pool.push(6);
                    pool.extend_from_slice(&value.to_bits().to_be_bytes());
                }
                CpEntry::Class(name) => {
                    pool.push(7);
                    write_u16(&mut pool, *name);
                }
                CpEntry::String(utf8) => {
                    pool.push(8);
                    write_u16(&mut pool, *utf8);
                }
                CpEntry::Fieldref(class, nat) => {
                    pool.push(9);
                    write_u16(&mut pool, *class);
                    write_u16(&mut pool, *nat);
                }
                CpEntry::Methodref(class, nat) => {
                    pool.push(10);
                    write_u16(&mut pool, *class);
                    write_u16(&mut pool, *nat);
                }
                CpEntry::InterfaceMethodref(class, nat) => {
                    pool.push(11);
                    write_u16(&mut pool, *class);
                    write_u16(&mut pool, *nat);
                }
                CpEntry::NameAndType(name, desc) => {
                    pool.push(12);
                    write_u16(&mut pool, *name);
                    write_u16(&mut pool, *desc);
                }
            }
        }
        out.extend_from_slice(&pool);
        write_u16(&mut out, self.access);
        write_u16(&mut out, this_class);
        write_u16(&mut out, super_class);
        write_u16(&mut out, interface_indices.len() as u16);
        for interface in interface_indices {
            write_u16(&mut out, interface);
        }
        write_u16(&mut out, field_entries.len() as u16);
        for (access, name, desc) in field_entries {
            write_u16(&mut out, access);
            write_u16(&mut out, name);
            write_u16(&mut out, desc);
            write_u16(&mut out, 0);
        }
        write_u16(&mut out, method_entries.len() as u16);
        for (access, name, desc, code_name, code_attr) in method_entries {
            write_u16(&mut out, access);
            write_u16(&mut out, name);
            write_u16(&mut out, desc);
            write_u16(&mut out, 1);
            write_u16(&mut out, code_name);
            write_u32(&mut out, code_attr.len() as u32);
            out.extend_from_slice(&code_attr);
        }
        write_u16(&mut out, 0);
        Ok(out)
    }
}
