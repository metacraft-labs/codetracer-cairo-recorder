//! StarkNet contract trace parsing and conversion.
//!
//! Parses trace output from `snforge --save-trace-data` and converts it
//! into CodeTracer trace events. This provides an alternative path for
//! recording StarkNet contract execution — instead of compiling and
//! running Cairo directly, users can run `snforge` separately and feed
//! the resulting trace files into this converter.

use std::path::{Path, PathBuf};

use eyre::{eyre, Context, Result};
use serde::{Deserialize, Serialize};

use codetracer_trace_types::{EventLogKind, Line, TypeKind, ValueRecord, NONE_VALUE};
use codetracer_trace_writer_nim::trace_writer::TraceWriter;
use codetracer_trace_writer_nim::{create_trace_writer, TraceEventsFileFormat};

// ---------------------------------------------------------------------------
// Trace entry types
// ---------------------------------------------------------------------------

/// A single entry in an snforge trace file.
///
/// Represents one observable event during StarkNet contract execution:
/// a contract call, storage access, or emitted event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum TraceEntry {
    /// A call from one contract to another (or to itself).
    ///
    /// M10 round-4: optional `visibility` / `self_kind` fields encode
    /// the StarkNet ABI decorator class for the called method:
    ///
    /// * `visibility` ∈ {"external", "view", "internal"}.  When
    ///   present, the function table entry the converter writes is
    ///   `<visibility>::<callee>::<selector>` so consumers can group
    ///   functions by visibility class without re-parsing the
    ///   contract source.  Absent → the legacy `<callee>::<selector>`
    ///   form is preserved (no behaviour change for existing
    ///   fixtures).
    /// * `self_kind` ∈ {"ref", "snapshot"}.  When present, the
    ///   converter emits a typed `ValueRecord::Reference` arg named
    ///   `self_kind` whose `mutable` flag is `true` for `"ref"` and
    ///   `false` for `"snapshot"` — pinning the @-vs-ref split that
    ///   distinguishes a state-mutating external from a read-only
    ///   view at the trace level.
    ///
    /// M10 round-5: optional `dispatcher_trait` field encodes the
    /// `#[starknet::interface]` Dispatcher pattern for cross-contract
    /// calls.  When present, the function table entry the converter
    /// writes is `<dispatcher_trait>::<callee>::<selector>` so
    /// consumers can group dispatcher-mediated calls under the
    /// trait identity, and a typed `ValueRecord::String` arg named
    /// `dispatcher_trait` is staged on the call so the trait
    /// identity surfaces alongside the canonical caller / callee /
    /// selector args.  Absent → the legacy `<callee>::<selector>`
    /// (or `<visibility>::<callee>::<selector>`) form is preserved.
    /// Mutual exclusivity: `visibility` and `dispatcher_trait` are
    /// independent — fixtures supply one or the other depending on
    /// whether the call is direct (visibility known) or mediated by
    /// a dispatcher (trait known).  When both are absent the
    /// pre-round-5 contract is preserved.
    ///
    /// A library call (`LibraryDispatcher`, `library_call_syscall`) runs
    /// a class's code in the caller's own context, so it has a
    /// `class_hash` instead of a `callee`; an entry names exactly one of
    /// the two.  The converter records it as the same call frame, named
    /// `<dispatcher_trait>::<selector>` (or `<class_hash>::<selector>`),
    /// with a `class_hash` arg in place of `callee` and a `call_kind`
    /// arg of `LibraryCall`; `visibility` does not apply to it and is not
    /// used in its name.
    #[serde(rename = "contract_call")]
    ContractCall {
        caller: String,
        #[serde(default)]
        callee: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        class_hash: String,
        selector: String,
        calldata: Vec<String>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        visibility: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        self_kind: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        dispatcher_trait: String,
    },

    /// A storage read operation.  `key` names the variable; `map_keys`
    /// (optional) are the keys of a `Map` entry, outermost first, as felt
    /// strings; `address` (optional) is the storage slot read, as a
    /// number below 2**251.  The slot is recorded as a `StorageAddress`
    /// and the map keys as an `Array<felt252>`.
    #[serde(rename = "storage_read")]
    StorageRead {
        contract: String,
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        map_keys: Vec<String>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        address: String,
        value: String,
    },

    /// A storage write operation, with the fields of
    /// [`TraceEntry::StorageRead`] and the slot's old and new values.
    #[serde(rename = "storage_write")]
    StorageWrite {
        contract: String,
        key: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        map_keys: Vec<String>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        address: String,
        old_value: String,
        new_value: String,
    },

    /// An event emitted by a contract.  `abi` (optional) is the event's
    /// entry from the contract class ABI; with it, the event's typed
    /// payload is recorded in the io_event metadata (see [`EventAbi`]).
    #[serde(rename = "event")]
    Event {
        contract: String,
        keys: Vec<String>,
        data: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        abi: Option<EventAbi>,
    },

    /// A StarkNet runtime syscall (e.g. `get_caller_address`,
    /// `get_block_timestamp`, `get_contract_address`).  M10 round-3:
    /// each surfaces as a Call/Return frame named after the syscall,
    /// with the return value typed by `return_kind`:
    ///
    /// * `"address"` — `ValueRecord::Raw` carrying the 32-byte
    ///   big-endian felt of a contract / wallet address.  Encoded as a
    ///   `0x`-prefixed hex string of up to 32 bytes (64 hex chars) in
    ///   the JSON; the recorder pads to 32 bytes.
    /// * `"u64"` — decoded from the decimal / `0x`-prefixed string;
    ///   `ValueRecord::Int` when it fits in an `i64`, else
    ///   `ValueRecord::BigInt`.  Used for the block-timestamp /
    ///   block-number / nonce-style syscalls.
    /// * `"u128"` — like `"u64"`, against a dedicated `u128` type id.
    /// * `"bool"` — `ValueRecord::Bool` (`true` / `false` / `1` / `0`).
    /// * `"felt252"` — the felt string (a number below P), typed
    ///   `felt252`.
    /// * `"struct"` — a struct value (`get_block_info`, `get_tx_info`):
    ///   `return_type` names the struct and `return_fields` lists its
    ///   fields in order, each with its own `kind` (any of the scalar
    ///   kinds above) and `value`.  It surfaces as a `ValueRecord::Struct`
    ///   whose type is `<return_type>{<field>,...}`; `return_value` is
    ///   unused.
    ///
    /// Unrecognised `return_kind` values fall back to a string-typed
    /// `ValueRecord::String` so the trace stays self-describing without
    /// pretending to know the value's shape.
    ///
    /// A missing `return_value` (for any kind but `"struct"`), a value
    /// that does not parse as its declared kind, and a struct return
    /// without a type name or fields are refused before any output is
    /// written, rather than recorded as a made-up value.
    ///
    /// `args` (optional) lists the syscall's arguments in call order, each
    /// a named felt; they surface as the frame's call args, typed
    /// `felt252`.  Absent → the frame has no args.  An argument that is
    /// not a felt is refused.
    #[serde(rename = "syscall")]
    Syscall {
        name: String,
        return_kind: String,
        #[serde(default)]
        return_value: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        return_type: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        return_fields: Vec<SyscallField>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<SyscallArg>,
    },

    /// A message the contract sent to L1 with
    /// `send_message_to_l1_syscall`.  The fields are those of a StarkNet
    /// message to L1: the sending contract, the L1 (Ethereum) destination
    /// and the felt payload, each felt as a decimal or `0x` hex string.
    ///
    /// The writer surfaces it twice: as a Call/Return frame named
    /// `<from_address>::send_message_to_l1_syscall` whose args are the
    /// destination (`ValueRecord::Raw` of type `EthAddress`, in its
    /// 20-byte form) and the payload (`ValueRecord::Sequence` of
    /// `felt252`, a `Span`), and as one `EventLogKind::EvmEvent` io_event
    /// tagged `L1Message:<from_address>` (its metadata, and the start of
    /// its text).  A destination wider than 20 bytes, a sender that is
    /// not a contract address and a payload item that is not a felt fail
    /// the write.
    #[serde(rename = "l1_message")]
    L1Message {
        from_address: String,
        to_address: String,
        payload: Vec<String>,
    },
}

/// Normalise an L1 (Ethereum) address to its 20-byte form: `0x` followed
/// by 40 lowercase hex digits, left-padded with zeros.
///
/// The input is a number as the trace JSON carries every felt: `0x` hex
/// or bare decimal.  Leading zeros are allowed as long as the value fits
/// in 20 bytes.  Anything else (no digits, a stray character, a value
/// wider than 160 bits) is not an Ethereum address and is refused.
pub fn eth_address_20_bytes(text: &str) -> Result<String> {
    match u256_bytes(text) {
        Some(bytes) if bytes[..12].iter().all(|&b| b == 0) => {
            Ok(format!("0x{}", hex(&bytes[12..])))
        }
        _ => Err(eyre!(
            "l1_message to_address: {text:?} is not a 20-byte Ethereum address"
        )),
    }
}

/// The StarkNet field prime P = 2**251 + 17 * 2**192 + 1, big-endian.
const FELT_PRIME: [u8; 32] = [
    0x08, 0, 0, 0, 0, 0, 0, 0x11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0x01,
];
/// Contract addresses are below 2**251 - 256 (StarkNet's address bound).
const CONTRACT_ADDRESS_BOUND: [u8; 32] = [
    0x07, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00,
];
/// Storage addresses are below 2**251.
const STORAGE_ADDRESS_BOUND: [u8; 32] = [
    0x08, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0,
];

/// Parse a number as the trace JSON carries it, `0x` (or `0X`) hex or bare
/// decimal, into 32 big-endian bytes.  `None` for anything else: no
/// digits, a sign, a stray character, or a value of 2**256 or more.
fn u256_bytes(text: &str) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    if let Some(digits) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let significant = digits.trim_start_matches('0');
        if significant.len() > 64 {
            return None;
        }
        for (i, c) in significant.chars().rev().enumerate() {
            let nibble = c.to_digit(16)? as u8;
            out[31 - i / 2] |= nibble << (4 * (i % 2));
        }
    } else {
        if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        for c in text.chars() {
            // out = out * 10 + digit, refusing a carry out of the top byte.
            let mut carry = c.to_digit(10)? as u16;
            for byte in out.iter_mut().rev() {
                let v = u16::from(*byte) * 10 + carry;
                *byte = (v & 0xff) as u8;
                carry = v >> 8;
            }
            if carry != 0 {
                return None;
            }
        }
    }
    Some(out)
}

/// A felt252: a number below P, as 32 big-endian bytes.
fn felt_bytes(text: &str) -> Option<[u8; 32]> {
    u256_bytes(text).filter(|b| *b < FELT_PRIME)
}

/// Lowercase hex digits of `bytes`, two per byte.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A storage variable as the io text names it: `<key>`, or for a `Map`
/// entry `<key>[<map key>, ...]`.
fn storage_path(key: &str, map_keys: &[String]) -> String {
    if map_keys.is_empty() {
        key.to_string()
    } else {
        format!("{key}[{}]", map_keys.join(", "))
    }
}

/// Write the args a storage access shares: `key`, then `map_keys` (an
/// `Array<felt252>`, for a `Map` entry) and `address` (the slot, a
/// `StorageAddress` of 32 bytes) when the trace carries them.
fn storage_args(
    writer: &mut dyn TraceWriter,
    key: &str,
    map_keys: &[String],
    address: &str,
    str_type_id: codetracer_trace_types::TypeId,
) {
    let _ = TraceWriter::arg(writer, "key", str_value(key, str_type_id));
    if !map_keys.is_empty() {
        let type_id = TraceWriter::ensure_type_id(writer, TypeKind::Seq, "Array<felt252>");
        let elements = map_keys.iter().map(|k| str_value(k, str_type_id)).collect();
        let _ = TraceWriter::arg(
            writer,
            "map_keys",
            ValueRecord::Sequence {
                elements,
                is_slice: false,
                type_id,
            },
        );
    }
    if !address.is_empty() {
        // Validated before writing; the fallback keeps the text as given.
        let r = u256_bytes(address)
            .map(|b| format!("0x{}", hex(&b)))
            .unwrap_or_else(|| address.to_string());
        let type_id = TraceWriter::ensure_type_id(writer, TypeKind::Raw, "StorageAddress");
        let _ = TraceWriter::arg(writer, "address", ValueRecord::Raw { r, type_id });
    }
}

/// Refuse a trace whose entries carry a value the writer would otherwise
/// have to make up or misread: an L1 destination that is not a 20-byte
/// Ethereum address, an L1 sender that is not a contract address, an L1
/// payload item, syscall argument or map key that is not a felt, a
/// storage slot that is not below 2**251, and a syscall return that does
/// not parse as its declared kind.
pub fn validate_snforge_entries(entries: &[TraceEntry]) -> Result<()> {
    for entry in entries {
        match entry {
            TraceEntry::L1Message {
                from_address,
                to_address,
                payload,
            } => {
                eth_address_20_bytes(to_address)?;
                if !u256_bytes(from_address).is_some_and(|b| b < CONTRACT_ADDRESS_BOUND) {
                    return Err(eyre!(
                        "l1_message from_address: {from_address:?} is not a contract address (a felt below 2**251 - 256)"
                    ));
                }
                if let Some((i, item)) = payload
                    .iter()
                    .enumerate()
                    .find(|(_, item)| felt_bytes(item).is_none())
                {
                    return Err(eyre!("l1_message payload[{i}]: {item:?} is not a felt252"));
                }
            }
            TraceEntry::ContractCall {
                callee,
                class_hash,
                selector,
                ..
            } => {
                if !callee.is_empty() && !class_hash.is_empty() {
                    return Err(eyre!(
                        "contract_call {selector}: callee and class_hash are both set; a call names one"
                    ));
                }
                if callee.is_empty() && class_hash.is_empty() {
                    return Err(eyre!(
                        "contract_call {selector}: callee is missing; expected a contract address, or a class_hash for a library call"
                    ));
                }
                if !class_hash.is_empty() && felt_bytes(class_hash).is_none() {
                    return Err(eyre!(
                        "contract_call {selector}: class_hash: {class_hash:?} is not a felt252"
                    ));
                }
            }
            TraceEntry::Event {
                keys,
                data,
                abi: Some(abi),
                ..
            } => {
                event_payload(keys, data, abi)?;
            }
            TraceEntry::Syscall { name, args, .. } => {
                if let Some(arg) = args.iter().find(|a| felt_bytes(&a.value).is_none()) {
                    return Err(eyre!(
                        "syscall {name}: args.{}: {:?} is not a felt252",
                        arg.name,
                        arg.value
                    ));
                }
                parse_syscall_return(entry)?;
            }
            TraceEntry::StorageRead {
                contract,
                key,
                map_keys,
                address,
                ..
            }
            | TraceEntry::StorageWrite {
                contract,
                key,
                map_keys,
                address,
                ..
            } => {
                let op = match entry {
                    TraceEntry::StorageRead { .. } => "storage_read",
                    _ => "storage_write",
                };
                if let Some((i, bad)) = map_keys
                    .iter()
                    .enumerate()
                    .find(|(_, k)| felt_bytes(k).is_none())
                {
                    return Err(eyre!(
                        "{op} {contract}:{key}: map_keys[{i}]: {bad:?} is not a felt252"
                    ));
                }
                if !address.is_empty()
                    && !u256_bytes(address).is_some_and(|b| b < STORAGE_ADDRESS_BOUND)
                {
                    return Err(eyre!(
                        "{op} {contract}:{key}: address: {address:?} is not a storage address (a felt below 2**251)"
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// One named argument of a [`TraceEntry::Syscall`]: the parameter name
/// and the felt passed for it (a decimal or `0x` hex string).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyscallArg {
    pub name: String,
    pub value: String,
}

/// One field of a struct-valued [`TraceEntry::Syscall`] return: its name,
/// its scalar kind (`address`, `u64`, `u128`, `bool`, `felt252`) and its
/// value as the trace JSON carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyscallField {
    pub name: String,
    pub kind: String,
    pub value: String,
}

/// A syscall return value parsed from its declared kind.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SyscallValue {
    /// `0x` plus 64 hex digits.
    Address(String),
    U64(u64),
    U128(u128),
    Bool(bool),
    Felt(String),
    /// An unrecognised kind: kept as its text.
    Other(String),
    Struct {
        type_name: String,
        field_names: Vec<String>,
        fields: Vec<SyscallValue>,
    },
}

/// Parse a decimal or `0x` hex unsigned integer below 2**128.
fn parse_unsigned(value: &str) -> Option<u128> {
    let bytes = u256_bytes(value)?;
    let (high, low) = bytes.split_at(16);
    if high.iter().any(|&b| b != 0) {
        return None;
    }
    Some(u128::from_be_bytes(low.try_into().ok()?))
}

/// Parse one scalar syscall value of `kind`.  The error is the reason,
/// without the syscall context.
fn parse_syscall_scalar(kind: &str, value: &str) -> std::result::Result<SyscallValue, String> {
    let not = |what: &str| format!("{value:?} is not {what}");
    match kind {
        "address" => match u256_bytes(value) {
            Some(bytes) if bytes < CONTRACT_ADDRESS_BOUND => {
                Ok(SyscallValue::Address(format!("0x{}", hex(&bytes))))
            }
            _ => Err(not(&kind_noun(kind))),
        },
        "u64" => parse_unsigned(value)
            .and_then(|v| u64::try_from(v).ok())
            .map(SyscallValue::U64)
            .ok_or_else(|| not("a u64")),
        "u128" => parse_unsigned(value)
            .map(SyscallValue::U128)
            .ok_or_else(|| not("a u128")),
        "bool" => match value.to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(SyscallValue::Bool(true)),
            "false" | "0" => Ok(SyscallValue::Bool(false)),
            _ => Err(not("a bool")),
        },
        "felt252" => match felt_bytes(value) {
            Some(_) => Ok(SyscallValue::Felt(value.to_string())),
            None => Err(not("a felt252")),
        },
        _ => Ok(SyscallValue::Other(value.to_string())),
    }
}

/// The entry of an event in a contract class ABI (as Scarb writes it in
/// the contract class JSON), for an event struct: its name and its
/// members, each a `#[key]` member (`kind: "key"`) or a data member
/// (`kind: "data"`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventAbi {
    pub name: String,
    pub kind: String,
    pub members: Vec<EventAbiMember>,
}

/// One member of an [`EventAbi`]: its name, its Cairo type path
/// (`core::integer::u128`), and its kind (`key` or `data`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventAbiMember {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    pub kind: String,
}

/// Types that serialize to exactly one felt, by the last segment of
/// their path.
const ONE_FELT_TYPES: [&str; 16] = [
    "felt252",
    "ContractAddress",
    "ClassHash",
    "EthAddress",
    "StorageAddress",
    "bool",
    "u8",
    "u16",
    "u32",
    "u64",
    "u128",
    "i8",
    "i16",
    "i32",
    "i64",
    "i128",
];

/// Read one felt `value` as the one-felt type `short` (the last segment
/// of its path) and show it: an unsigned integer, address or felt as the
/// trace gives it, a bool as `true` / `false`, and a signed integer below
/// zero (the field element `p - |v|`) as `-|v|`.  `None` when the value is
/// not a felt or is out of the type's range.
fn one_felt_value(short: &str, value: &str) -> Option<String> {
    let bytes = felt_bytes(value)?;
    let as_given = Some(value.to_string());
    let below_bits = |b: &[u8; 32], bits: u32| -> bool {
        // b < 2**bits, for bits <= 255.
        let full = (256 - bits) as usize / 8;
        let rem = (256 - bits) % 8;
        b[..full].iter().all(|&x| x == 0) && (rem == 0 || b[full] >> (8 - rem) == 0)
    };
    match short {
        "felt252" | "ClassHash" => as_given,
        "ContractAddress" => (bytes < CONTRACT_ADDRESS_BOUND).then_some(value.to_string()),
        "StorageAddress" => (bytes < STORAGE_ADDRESS_BOUND).then_some(value.to_string()),
        "EthAddress" => below_bits(&bytes, 160).then_some(value.to_string()),
        "bool" => match parse_unsigned(value)? {
            0 => Some("false".to_string()),
            1 => Some("true".to_string()),
            _ => None,
        },
        "u8" | "u16" | "u32" | "u64" | "u128" => {
            let bits: u32 = short[1..].parse().ok()?;
            below_bits(&bytes, bits).then_some(value.to_string())
        }
        "i8" | "i16" | "i32" | "i64" | "i128" => {
            let bits: u32 = short[1..].parse().ok()?;
            if below_bits(&bytes, bits - 1) {
                return Some(parse_unsigned(value)?.to_string());
            }
            // Negative: p - bytes, at most 2**(bits - 1).
            let mut neg = [0u8; 32];
            let mut borrow = 0i16;
            for k in (0..32).rev() {
                let d = FELT_PRIME[k] as i16 - bytes[k] as i16 - borrow;
                borrow = i16::from(d < 0);
                neg[k] = d.rem_euclid(256) as u8;
            }
            let magnitude = u128::from_be_bytes(neg[16..].try_into().ok()?);
            let fits = neg[..16].iter().all(|&x| x == 0) && magnitude <= 1u128 << (bits - 1);
            fits.then(|| format!("-{magnitude}"))
        }
        _ => None,
    }
}

/// Read an event's keys and data with its ABI entry and show the typed
/// payload: `Transfer { #[key] from: ContractAddress = 0xaaa, to:
/// ContractAddress = 0xbbb, amount: u128 = 100 }`.  `keys[0]` is the
/// event's selector; the `#[key]` members take the keys after it in
/// order, and the data members take `data` in order, one felt each.  An
/// ABI that does not match the event, or a member that is not one felt
/// (a `u256`, a nested or flattened event), is refused.
pub fn event_payload(keys: &[String], data: &[String], abi: &EventAbi) -> Result<String> {
    let name = &abi.name;
    if abi.kind != "struct" {
        return Err(eyre!("event {name}: abi kind {:?} is not struct", abi.kind));
    }
    for m in &abi.members {
        if m.kind != "key" && m.kind != "data" {
            return Err(eyre!(
                "event {name}: abi member {}: kind {:?} is not key or data",
                m.name,
                m.kind
            ));
        }
        let short = m.ty.rsplit("::").next().unwrap_or(&m.ty);
        if !ONE_FELT_TYPES.contains(&short) {
            return Err(eyre!(
                "event {name}: abi member {}: {} is not a one-felt type",
                m.name,
                m.ty
            ));
        }
    }
    match keys.first() {
        None => {
            return Err(eyre!(
                "event {name}: keys is empty; the event's selector comes first"
            ))
        }
        Some(selector) if felt_bytes(selector).is_none() => {
            return Err(eyre!(
                "event {name}: keys[0]: {selector:?} is not a felt252"
            ));
        }
        Some(_) => {}
    }
    let key_members = abi.members.iter().filter(|m| m.kind == "key").count();
    let data_members = abi.members.len() - key_members;
    let event_keys = keys.len().saturating_sub(1);
    if key_members != event_keys {
        return Err(eyre!(
            "event {name}: abi has {key_members} key members, but the event has {event_keys} keys after its selector"
        ));
    }
    if data_members != data.len() {
        return Err(eyre!(
            "event {name}: abi has {data_members} data members, but the event has {} data felts",
            data.len()
        ));
    }
    let mut key_values = keys.iter().enumerate().skip(1);
    let mut data_values = data.iter().enumerate();
    let mut fields = Vec::new();
    for m in &abi.members {
        let short = m.ty.rsplit("::").next().unwrap_or(&m.ty);
        let (field, (i, value)) = if m.kind == "key" {
            ("keys", key_values.next().expect("counted above"))
        } else {
            ("data", data_values.next().expect("counted above"))
        };
        let Some(shown) = one_felt_value(short, value) else {
            let ty = if felt_bytes(value).is_none() {
                "felt252"
            } else {
                short
            };
            let article = if ty.starts_with(['i', 'E']) {
                "an"
            } else {
                "a"
            };
            return Err(eyre!(
                "event {name}: {field}[{i}]: {value:?} is not {article} {ty}"
            ));
        };
        let key = if m.kind == "key" { "#[key] " } else { "" };
        fields.push(format!("{key}{}: {short} = {shown}", m.name));
    }
    Ok(format!("{name} {{ {} }}", fields.join(", ")))
}

/// The type a syscall `return_kind` names, with its article, as the
/// refusal messages spell it: "an address", "a u64", ...
fn kind_noun(kind: &str) -> String {
    match kind {
        "address" => "an address".to_string(),
        _ => format!("a {kind}"),
    }
}

/// Parse the return value of a [`TraceEntry::Syscall`]; any other entry
/// is an error (callers pass syscalls only).
fn parse_syscall_return(entry: &TraceEntry) -> Result<SyscallValue> {
    let TraceEntry::Syscall {
        name,
        return_kind,
        return_value,
        return_type,
        return_fields,
        ..
    } = entry
    else {
        return Err(eyre!("not a syscall entry: {entry:?}"));
    };
    if return_kind != "struct" {
        if return_value.is_empty() {
            return Err(eyre!(
                "syscall {name}: return_value is missing; expected {}",
                kind_noun(return_kind)
            ));
        }
        return parse_syscall_scalar(return_kind, return_value)
            .map_err(|reason| eyre!("syscall {name}: return_value: {reason}"));
    }
    let missing = match (return_type.is_empty(), return_fields.is_empty()) {
        (true, true) => Some("return_type and return_fields are"),
        (true, false) => Some("return_type is"),
        (false, true) => Some("return_fields is"),
        (false, false) => None,
    };
    if let Some(missing) = missing {
        return Err(eyre!(
            "syscall {name}: {missing} missing; a struct return needs both"
        ));
    }
    let fields = return_fields
        .iter()
        .map(|f| {
            parse_syscall_scalar(&f.kind, &f.value)
                .map_err(|reason| eyre!("syscall {name}: return_fields.{}: {reason}", f.name))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(SyscallValue::Struct {
        type_name: return_type.clone(),
        field_names: return_fields.iter().map(|f| f.name.clone()).collect(),
        fields,
    })
}

/// An unsigned integer as `ValueRecord::Int` when it fits in an `i64`,
/// else as a `ValueRecord::BigInt` (big-endian magnitude).
fn unsigned_record(v: u128, type_id: codetracer_trace_types::TypeId) -> ValueRecord {
    match i64::try_from(v) {
        Ok(i) => ValueRecord::Int { i, type_id },
        Err(_) => {
            let bytes = v.to_be_bytes();
            let first = bytes
                .iter()
                .position(|&b| b != 0)
                .unwrap_or(bytes.len() - 1);
            ValueRecord::BigInt {
                b: bytes[first..].to_vec(),
                negative: false,
                type_id,
            }
        }
    }
}

/// Write the type of a parsed syscall value and build its `ValueRecord`.
/// A struct's field types are registered before the struct's own type.
fn syscall_value_record(
    writer: &mut dyn TraceWriter,
    value: &SyscallValue,
    str_type_id: codetracer_trace_types::TypeId,
) -> ValueRecord {
    match value {
        SyscallValue::Address(r) => ValueRecord::Raw {
            r: r.clone(),
            type_id: TraceWriter::ensure_type_id(writer, TypeKind::Raw, "Address"),
        },
        SyscallValue::U64(v) => unsigned_record(
            u128::from(*v),
            TraceWriter::ensure_type_id(writer, TypeKind::Int, "u64"),
        ),
        SyscallValue::U128(v) => unsigned_record(
            *v,
            TraceWriter::ensure_type_id(writer, TypeKind::Int, "u128"),
        ),
        SyscallValue::Bool(b) => ValueRecord::Bool {
            b: *b,
            type_id: TraceWriter::ensure_type_id(writer, TypeKind::Bool, "bool"),
        },
        SyscallValue::Felt(text) | SyscallValue::Other(text) => str_value(text, str_type_id),
        SyscallValue::Struct {
            type_name,
            field_names,
            fields,
        } => {
            let field_values = fields
                .iter()
                .map(|f| syscall_value_record(writer, f, str_type_id))
                .collect();
            let lang_type = format!("{type_name}{{{}}}", field_names.join(","));
            ValueRecord::Struct {
                field_values,
                type_id: TraceWriter::ensure_type_id(writer, TypeKind::Struct, &lang_type),
            }
        }
    }
}

/// Top-level structure of an snforge trace file produced by
/// `snforge --save-trace-data`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnforgeTrace {
    /// The test or entry-point name that produced this trace.
    #[serde(default)]
    pub test_name: String,

    /// Contract address of the test runner / entry point.
    #[serde(default)]
    pub contract_address: String,

    /// Ordered list of trace entries.
    pub entries: Vec<TraceEntry>,
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Parse an snforge trace file (JSON) into a vector of [`TraceEntry`] values.
pub fn parse_snforge_trace(path: &Path) -> Result<Vec<TraceEntry>> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read snforge trace file: {}", path.display()))?;

    let trace: SnforgeTrace = serde_json::from_str(&content)
        .with_context(|| format!("failed to parse snforge trace JSON: {}", path.display()))?;

    Ok(trace.entries)
}

/// Wrap a string snippet as a `ValueRecord::String` typed as the
/// already-registered Cairo `felt252` string type.
///
/// All snforge trace fields are JSON strings (felt252 hex / decimal
/// representations).  Wrapping them in `ValueRecord::String` keeps the
/// downstream `arg(name, value)` / `register_variable_*` plumbing
/// uniform with the Cairo source-trace path.
fn str_value(text: &str, str_type_id: codetracer_trace_types::TypeId) -> ValueRecord {
    ValueRecord::String {
        text: text.to_string(),
        type_id: str_type_id,
    }
}

// ---------------------------------------------------------------------------
// Conversion to CodeTracer events
// ---------------------------------------------------------------------------

/// A CodeTracer-compatible trace event produced from an snforge trace entry.
///
/// These mirror the events that `TraceWriter` emits (Step, Call, Return,
/// VariableName, Value) but are kept as plain data so that they can be
/// inspected and tested without a live `TraceWriter`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceEvent {
    /// A step at a synthetic line.
    Step { line: u32 },

    /// A function/contract call.
    Call { name: String },

    /// A return from a call.
    Return,

    /// A variable binding (name + string value).
    Variable { name: String, value: String },
}

/// Convert a slice of [`TraceEntry`] values into a sequence of
/// [`TraceEvent`] values suitable for writing via `TraceWriter`.
///
/// The conversion assigns a synthetic line number to each entry
/// (starting at 1) so that the CodeTracer UI can display them in order.
pub fn convert_snforge_trace(entries: &[TraceEntry]) -> Vec<TraceEvent> {
    let mut events = Vec::new();

    for (line, entry) in (1_u32..).zip(entries.iter()) {
        match entry {
            TraceEntry::ContractCall {
                caller,
                callee,
                class_hash,
                selector,
                calldata,
                ..
            } => {
                // A library call names its class hash where a contract
                // call names its callee.
                let (target, target_value) = if class_hash.is_empty() {
                    ("callee", callee)
                } else {
                    ("class_hash", class_hash)
                };
                let name = format!("{}::{}", target_value, selector);
                events.push(TraceEvent::Step { line });
                events.push(TraceEvent::Call { name });
                events.push(TraceEvent::Variable {
                    name: "caller".to_string(),
                    value: caller.clone(),
                });
                events.push(TraceEvent::Variable {
                    name: target.to_string(),
                    value: target_value.clone(),
                });
                events.push(TraceEvent::Variable {
                    name: "selector".to_string(),
                    value: selector.clone(),
                });
                if !calldata.is_empty() {
                    events.push(TraceEvent::Variable {
                        name: "calldata".to_string(),
                        value: format!("[{}]", calldata.join(", ")),
                    });
                }
                events.push(TraceEvent::Return);
            }
            TraceEntry::StorageRead {
                contract,
                key,
                map_keys,
                value,
                ..
            } => {
                events.push(TraceEvent::Step { line });
                events.push(TraceEvent::Call {
                    name: format!("{}::storage_read", contract),
                });
                events.push(TraceEvent::Variable {
                    name: "key".to_string(),
                    value: storage_path(key, map_keys),
                });
                events.push(TraceEvent::Variable {
                    name: "value".to_string(),
                    value: value.clone(),
                });
                events.push(TraceEvent::Return);
            }
            TraceEntry::StorageWrite {
                contract,
                key,
                map_keys,
                old_value,
                new_value,
                ..
            } => {
                events.push(TraceEvent::Step { line });
                events.push(TraceEvent::Call {
                    name: format!("{}::storage_write", contract),
                });
                events.push(TraceEvent::Variable {
                    name: "key".to_string(),
                    value: storage_path(key, map_keys),
                });
                events.push(TraceEvent::Variable {
                    name: "old_value".to_string(),
                    value: old_value.clone(),
                });
                events.push(TraceEvent::Variable {
                    name: "new_value".to_string(),
                    value: new_value.clone(),
                });
                events.push(TraceEvent::Return);
            }
            TraceEntry::Event {
                contract,
                keys,
                data,
                ..
            } => {
                events.push(TraceEvent::Step { line });
                events.push(TraceEvent::Call {
                    name: format!("{}::emit_event", contract),
                });
                if !keys.is_empty() {
                    events.push(TraceEvent::Variable {
                        name: "event_keys".to_string(),
                        value: format!("[{}]", keys.join(", ")),
                    });
                }
                if !data.is_empty() {
                    events.push(TraceEvent::Variable {
                        name: "event_data".to_string(),
                        value: format!("[{}]", data.join(", ")),
                    });
                }
                events.push(TraceEvent::Return);
            }
            TraceEntry::Syscall {
                name,
                return_kind,
                return_value,
                return_type,
                return_fields,
                args,
            } => {
                // Mirror the contract_call / storage_* shape: emit a
                // Step + Call + Variable(return) + Return triple.  The
                // syscall name is unprefixed because syscalls are global
                // to the StarkNet runtime — the dedicated Cairo
                // converter writer arm pairs each syscall with the
                // contract address it was invoked from.
                events.push(TraceEvent::Step { line });
                events.push(TraceEvent::Call { name: name.clone() });
                for arg in args {
                    events.push(TraceEvent::Variable {
                        name: arg.name.clone(),
                        value: arg.value.clone(),
                    });
                }
                events.push(TraceEvent::Variable {
                    name: "return_kind".to_string(),
                    value: return_kind.clone(),
                });
                // A struct return has no `return_value` of its own: show
                // its fields.
                let value = if return_kind == "struct" {
                    let fields: Vec<String> = return_fields
                        .iter()
                        .map(|f| format!("{}: {}", f.name, f.value))
                        .collect();
                    format!("{return_type} {{ {} }}", fields.join(", "))
                } else {
                    return_value.clone()
                };
                events.push(TraceEvent::Variable {
                    name: "return_value".to_string(),
                    value,
                });
                events.push(TraceEvent::Return);
            }
            TraceEntry::L1Message {
                from_address,
                to_address,
                payload,
            } => {
                events.push(TraceEvent::Step { line });
                events.push(TraceEvent::Call {
                    name: format!("{}::send_message_to_l1_syscall", from_address),
                });
                // The 20-byte form, as the writer records it; this
                // converter does not validate, so a malformed address
                // is passed through as it is.
                events.push(TraceEvent::Variable {
                    name: "to_address".to_string(),
                    value: eth_address_20_bytes(to_address).unwrap_or_else(|_| to_address.clone()),
                });
                events.push(TraceEvent::Variable {
                    name: "payload".to_string(),
                    value: format!("[{}]", payload.join(", ")),
                });
                events.push(TraceEvent::Return);
            }
        }
    }

    events
}

// ---------------------------------------------------------------------------
// Writing converted trace to CodeTracer files
// ---------------------------------------------------------------------------

/// Write converted snforge trace entries to CodeTracer output files.
///
/// Creates the canonical CTFS multi-stream `.ct` container plus
/// `trace_metadata.json` / `trace_paths.json` sidecars in `out_dir`,
/// mirroring the output of the `record` subcommand.
///
/// The recorder is CTFS-only — see `Recorder-CLI-Conventions.md` §4 in
/// `codetracer-specs`.  Use `ct print` from `codetracer-trace-format-nim`
/// to convert the produced bundle to JSON or other text forms.
pub fn write_starknet_trace(
    trace_path: &Path,
    entries: &[TraceEntry],
    out_dir: &Path,
) -> Result<()> {
    // Refuse a malformed trace before any output is created, so a bad
    // trace leaves no partial recording behind.
    validate_snforge_entries(entries)?;

    let program_str = trace_path.to_string_lossy();
    // CTFS-only.  Pre-2026-05-08 this function took a format parameter
    // and the CLI exposed `--format ctfs|binary|json`.  The convention
    // now mandates CTFS exclusively for all recorders.
    let format = TraceEventsFileFormat::Ctfs;
    let mut writer = create_trace_writer(&program_str, &[], format);

    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("cannot create output dir: {}", out_dir.display()))?;

    // CTFS multi-stream container.
    let events_filename = "trace.ctfs";
    let events_path = out_dir.join(events_filename);

    TraceWriter::begin_writing_trace_events(&mut *writer, &events_path)
        .map_err(|e| eyre!("{e}"))?;

    // FU-Column-Aware-Nav-Cairo: enable column-aware mode
    // unconditionally so `meta.dat` bit 4 (FLAG_HAS_COLUMN_AWARE_STEPS)
    // is set even on traces that don't carry per-statement columns.
    // The snforge JSON path emits synthetic line counters (one per
    // entry), so the per-step column field is `None` — but downstream
    // readers still rely on the flag to decide whether to surface a
    // column field at all.  Mirrors the contract from
    // `tests/test_column_aware_steps.rs::test_column_aware_flag_set_when_no_columns_provided`
    // in the Solana recorder.
    TraceWriter::enable_column_aware_steps(&mut *writer);

    // M-capability-flags: Cairo's source map resolves each VM PC to a
    // single statement-start; column breakpoints and column motions
    // are both well-defined, so advertise the capabilities.
    writer.enable_column_breakpoints_support();
    writer.enable_column_motions_support();

    // Best-effort per-line byte table for the trace path.  The path is
    // a JSON trace file (not a Cairo source), so the table only carries
    // meaningful per-line counts when the caller happened to point at
    // an on-disk file — synthetic / missing paths degrade to an empty
    // table, which the writer treats as "no per-line data" and the
    // reader falls back to surfacing `None` for columns on this path.
    let line_lengths = crate::source_map::read_line_lengths_for_path(trace_path);
    let _ = TraceWriter::register_path_with_line_lengths(&mut *writer, trace_path, &line_lengths);

    TraceWriter::start(&mut *writer, trace_path, Line(1));

    let str_type_id = TraceWriter::ensure_type_id(&mut *writer, TypeKind::String, "felt252");

    // Recover the trace's `contract_address` field — the qualifying
    // prefix for syscall function names until the first contract call
    // (see `current_contract` below), so consumers can group all of a
    // contract's syscalls under one identity.  Failure
    // to re-parse falls back to an empty prefix (the syscall function
    // name then surfaces unprefixed) — the test pin still holds, just
    // without the contract-address grouping.
    let entry_contract: String = std::fs::read_to_string(trace_path)
        .ok()
        .and_then(|s| serde_json::from_str::<SnforgeTrace>(&s).ok())
        .map(|t| t.contract_address)
        .unwrap_or_default();

    // Walk entries directly so we can:
    //   - stage call args via TraceWriter::arg(name, value) before
    //     register_call (audit (b) — same pattern as Move 1.46 / Cardano 1.48).
    //   - route `Event` entries through register_special_event with
    //     EventLogKind::EvmEvent (audit (c) — same pattern as EVM 1.39).
    //
    // The legacy convert_snforge_trace() path is preserved for unit-test
    // backward compatibility but is no longer the source of truth for
    // writing; it remains exposed for data-conversion fixtures.
    //
    // A syscall runs inside the contract call before it: its frame is
    // named after that call's callee, or after the trace's
    // `contract_address` before any contract call.
    let mut current_contract = entry_contract;
    for (line, entry) in (1_u32..).zip(entries.iter()) {
        // A library call runs in the caller's context: the frames after
        // it still belong to the calling contract.
        if let TraceEntry::ContractCall { callee, .. } = entry {
            if !callee.is_empty() {
                current_contract = callee.clone();
            }
        }
        match entry {
            TraceEntry::ContractCall {
                caller,
                callee,
                class_hash,
                selector,
                calldata,
                visibility,
                self_kind,
                dispatcher_trait,
            } => {
                let library_call = !class_hash.is_empty();
                // FU-Column-Aware-Nav-Cairo: synthetic per-entry line
                // counter — no source column to surface.  `None` keeps
                // the wire-side column field absent on this step while
                // the column-aware flag (set above) still latches the
                // `meta.dat` bit so downstream readers know to look
                // for columns on other traces from this recorder.
                TraceWriter::register_step_with_column(
                    &mut *writer,
                    trace_path,
                    Line(line as i64),
                    None,
                );
                // M10 round-4 / round-5: choose the function table
                // name based on which optional decorator field is
                // present.  `dispatcher_trait` (round-5) wins over
                // `visibility` (round-4) when both are supplied —
                // dispatcher-mediated calls cross trait boundaries
                // and the trait identity is the more specific
                // grouping.  Absent → preserve the legacy
                // `<callee>::<selector>` form so existing fixtures
                // keep their pinned function-table strings.
                let name = if library_call {
                    // A library call has no callee contract: the trait
                    // (or, without one, the class hash) names it.
                    if dispatcher_trait.is_empty() {
                        format!("{}::{}", class_hash, selector)
                    } else {
                        format!("{}::{}", dispatcher_trait, selector)
                    }
                } else if !dispatcher_trait.is_empty() {
                    format!("{}::{}::{}", dispatcher_trait, callee, selector)
                } else if !visibility.is_empty() {
                    format!("{}::{}::{}", visibility, callee, selector)
                } else {
                    format!("{}::{}", callee, selector)
                };
                let fn_id =
                    TraceWriter::ensure_function_id(&mut *writer, &name, trace_path, Line(1));

                // Stage caller / callee / selector / each calldata felt as
                // canonical call args.  These were previously emitted as
                // scoped Variables, which surfaces them in the locals pane
                // but not on CallRecord.args (audit (b)).
                let _ = TraceWriter::arg(&mut *writer, "caller", str_value(caller, str_type_id));
                let (target, target_value) = if library_call {
                    ("class_hash", class_hash)
                } else {
                    ("callee", callee)
                };
                let _ =
                    TraceWriter::arg(&mut *writer, target, str_value(target_value, str_type_id));
                let _ =
                    TraceWriter::arg(&mut *writer, "selector", str_value(selector, str_type_id));
                for (idx, item) in calldata.iter().enumerate() {
                    let _ = TraceWriter::arg(
                        &mut *writer,
                        &format!("calldata{idx}"),
                        str_value(item, str_type_id),
                    );
                }
                // M10 round-4: when the JSON entry carries a
                // `self_kind`, emit a typed `ValueRecord::Reference`
                // arg distinguishing `ref self` (mutable=true) from
                // `@self` (mutable=false).  Absent → no `self_kind`
                // arg is emitted, preserving the legacy contract for
                // fixtures that don't care about the @-vs-ref split.
                if !self_kind.is_empty() {
                    let mutable = self_kind == "ref";
                    let ref_type_id =
                        TraceWriter::ensure_type_id(&mut *writer, TypeKind::Ref, "Self");
                    let value = ValueRecord::Reference {
                        dereferenced: Box::new(NONE_VALUE),
                        address: 0,
                        mutable,
                        type_id: ref_type_id,
                    };
                    let _ = TraceWriter::arg(&mut *writer, "self_kind", value);
                }
                // M10 round-5: when the JSON entry carries a
                // `dispatcher_trait`, surface the trait identity as
                // a typed `ValueRecord::String` arg so consumers can
                // group all dispatcher-mediated calls under the
                // trait name without re-parsing the function-table
                // string.  Absent → no `dispatcher_trait` arg is
                // emitted.
                if !dispatcher_trait.is_empty() {
                    let _ = TraceWriter::arg(
                        &mut *writer,
                        "dispatcher_trait",
                        str_value(dispatcher_trait, str_type_id),
                    );
                }
                if library_call {
                    let _ = TraceWriter::arg(
                        &mut *writer,
                        "call_kind",
                        str_value("LibraryCall", str_type_id),
                    );
                }

                TraceWriter::register_call(&mut *writer, fn_id, vec![]);
                TraceWriter::register_return(&mut *writer, NONE_VALUE);
            }
            TraceEntry::StorageRead {
                contract,
                key,
                map_keys,
                address,
                value,
            } => {
                // FU-Column-Aware-Nav-Cairo: synthetic per-entry line
                // counter — no source column to surface.  `None` keeps
                // the wire-side column field absent on this step while
                // the column-aware flag (set above) still latches the
                // `meta.dat` bit so downstream readers know to look
                // for columns on other traces from this recorder.
                TraceWriter::register_step_with_column(
                    &mut *writer,
                    trace_path,
                    Line(line as i64),
                    None,
                );
                let name = format!("{}::storage_read", contract);
                let fn_id =
                    TraceWriter::ensure_function_id(&mut *writer, &name, trace_path, Line(1));
                storage_args(&mut *writer, key, map_keys, address, str_type_id);
                let _ = TraceWriter::arg(&mut *writer, "value", str_value(value, str_type_id));
                TraceWriter::register_call(&mut *writer, fn_id, vec![]);
                TraceWriter::register_return(&mut *writer, NONE_VALUE);
                // Surface the storage op as a canonical io_event so the
                // event log reflects the on-chain state read.  The
                // metadata is the bare op tag ("StorageRead") and the
                // content carries `<contract>:<key>=<value>` (a map
                // entry's key as `<key>[<map key>]`).  This pairs
                // with the corresponding StorageWrite arm below — both
                // route through register_special_event with the
                // canonical EventLogKind::Read / Write tags so frontend
                // consumers can render storage I/O alongside contract
                // events without re-parsing the call frame.
                let metadata = "StorageRead";
                let content = format!("{contract}:{}={value}", storage_path(key, map_keys));
                TraceWriter::register_special_event(
                    &mut *writer,
                    EventLogKind::Read,
                    metadata,
                    &content,
                );
            }
            TraceEntry::StorageWrite {
                contract,
                key,
                map_keys,
                address,
                old_value,
                new_value,
            } => {
                // FU-Column-Aware-Nav-Cairo: synthetic per-entry line
                // counter — no source column to surface.  `None` keeps
                // the wire-side column field absent on this step while
                // the column-aware flag (set above) still latches the
                // `meta.dat` bit so downstream readers know to look
                // for columns on other traces from this recorder.
                TraceWriter::register_step_with_column(
                    &mut *writer,
                    trace_path,
                    Line(line as i64),
                    None,
                );
                let name = format!("{}::storage_write", contract);
                let fn_id =
                    TraceWriter::ensure_function_id(&mut *writer, &name, trace_path, Line(1));
                storage_args(&mut *writer, key, map_keys, address, str_type_id);
                let _ =
                    TraceWriter::arg(&mut *writer, "old_value", str_value(old_value, str_type_id));
                let _ =
                    TraceWriter::arg(&mut *writer, "new_value", str_value(new_value, str_type_id));
                TraceWriter::register_call(&mut *writer, fn_id, vec![]);
                TraceWriter::register_return(&mut *writer, NONE_VALUE);
                // Mirror the StorageRead arm: emit a Write-kinded
                // special event whose content captures both the previous
                // and new felt values so a downstream consumer can
                // diff the storage slot without rebuilding state.
                let metadata = "StorageWrite";
                let content = format!(
                    "{contract}:{}={old_value}->{new_value}",
                    storage_path(key, map_keys)
                );
                TraceWriter::register_special_event(
                    &mut *writer,
                    EventLogKind::Write,
                    metadata,
                    &content,
                );
            }
            TraceEntry::Syscall { name, args, .. } => {
                // M10 round-3: each syscall surfaces as a Call/Return
                // pair named `<contract>::<syscall_name>` (the
                // contract-address prefix matches the storage_read /
                // storage_write naming so consumers can group all of
                // a call's effects under one contract id).  The
                // syscall return value rides on the call_exit event
                // as a typed `ValueRecord` whose shape depends on
                // `return_kind`:
                //
                //   * `"address"` — `ValueRecord::Raw` carrying the
                //     `0x`-prefixed hex string (zero-padded to 64
                //     chars / 32 bytes) so consumers can recover the
                //     raw 256-bit address without parsing.
                //   * `"u64"`     — `ValueRecord::Int` against a
                //     dedicated `u64` type id; the value is parsed
                //     from the JSON's decimal / `0x`-prefixed string.
                //   * `"bool"`    — `ValueRecord::Bool` against a
                //     dedicated `bool` type id; accepted JSON values
                //     are `"true"` / `"false"` (case-insensitive) and
                //     `"1"` / `"0"`.  Used by signature-verification
                //     syscalls (e.g. `check_ecdsa_signature`) whose
                //     return is a pure boolean.
                //   * `"u128"`, `"felt252"`, `"struct"` — see
                //     [`TraceEntry::Syscall`].
                //
                // Anything else falls back to a `ValueRecord::String`
                // so the trace stays self-describing.  A value that does
                // not parse as its declared kind was refused before the
                // writer was created.
                // FU-Column-Aware-Nav-Cairo: synthetic per-entry line
                // counter — no source column to surface.  `None` keeps
                // the wire-side column field absent on this step while
                // the column-aware flag (set above) still latches the
                // `meta.dat` bit so downstream readers know to look
                // for columns on other traces from this recorder.
                TraceWriter::register_step_with_column(
                    &mut *writer,
                    trace_path,
                    Line(line as i64),
                    None,
                );
                let qualified = if current_contract.is_empty() {
                    name.clone()
                } else {
                    format!("{current_contract}::{name}")
                };
                let fn_id =
                    TraceWriter::ensure_function_id(&mut *writer, &qualified, trace_path, Line(1));
                // The syscall's arguments, when the trace names them, as
                // felt252 call args (the shape contract_call calldata uses).
                for arg in args {
                    let _ = TraceWriter::arg(
                        &mut *writer,
                        &arg.name,
                        str_value(&arg.value, str_type_id),
                    );
                }
                TraceWriter::register_call(&mut *writer, fn_id, vec![]);
                // Validated before the writer was created.
                let parsed = parse_syscall_return(entry)?;
                let return_record = syscall_value_record(&mut *writer, &parsed, str_type_id);
                TraceWriter::register_return(&mut *writer, return_record);
            }
            TraceEntry::Event {
                contract,
                keys,
                data,
                abi,
            } => {
                // Starknet contract-emitted log events are structured
                // (keys, data) records — analogous to EVM LOG opcodes.
                // Route them through register_special_event with the
                // canonical EventLogKind::EvmEvent kind so the frontend
                // event-log pane surfaces them as structured log records
                // rather than synthetic stdout text.  This mirrors the
                // EVM (1.39) routing for LOG-style events.
                //
                // The io_event's text repeats the `StarknetEvent:<contract>`
                // tag and keeps the keys and data apart, so a reader of
                // `text` alone can tell them apart; the metadata carries
                // the tag and, with the event's ABI, the typed payload.
                // FU-Column-Aware-Nav-Cairo: synthetic per-entry line
                // counter — no source column to surface.  `None` keeps
                // the wire-side column field absent on this step while
                // the column-aware flag (set above) still latches the
                // `meta.dat` bit so downstream readers know to look
                // for columns on other traces from this recorder.
                TraceWriter::register_step_with_column(
                    &mut *writer,
                    trace_path,
                    Line(line as i64),
                    None,
                );
                // With the event's ABI entry, the metadata also carries the
                // typed payload: `Transfer { #[key] from: ContractAddress =
                // 0xaaa, ... }`.  The entries were validated up front.
                let tag = format!("StarknetEvent:{contract}");
                let metadata = match abi {
                    Some(abi) => format!("{tag} {}", event_payload(keys, data, abi)?),
                    None => tag.clone(),
                };
                let content = format!(
                    "{tag} keys=[{}] data=[{}]",
                    keys.join(", "),
                    data.join(", "),
                );
                TraceWriter::register_special_event(
                    &mut *writer,
                    EventLogKind::EvmEvent,
                    &metadata,
                    &content,
                );
            }
            TraceEntry::L1Message {
                from_address,
                to_address,
                payload,
            } => {
                // Synthetic per-entry line, no source column (see the
                // contract_call arm).
                TraceWriter::register_step_with_column(
                    &mut *writer,
                    trace_path,
                    Line(line as i64),
                    None,
                );
                let name = format!("{from_address}::send_message_to_l1_syscall");
                let fn_id =
                    TraceWriter::ensure_function_id(&mut *writer, &name, trace_path, Line(1));
                // Validated before the writer was created.
                let to = eth_address_20_bytes(to_address)?;
                let eth_id = TraceWriter::ensure_type_id(&mut *writer, TypeKind::Raw, "EthAddress");
                let _ = TraceWriter::arg(
                    &mut *writer,
                    "to_address",
                    ValueRecord::Raw {
                        r: to.clone(),
                        type_id: eth_id,
                    },
                );
                // The syscall takes its payload as a `Span<felt252>`.
                let span_id =
                    TraceWriter::ensure_type_id(&mut *writer, TypeKind::Seq, "Span<felt252>");
                let _ = TraceWriter::arg(
                    &mut *writer,
                    "payload",
                    ValueRecord::Sequence {
                        elements: payload
                            .iter()
                            .map(|felt| str_value(felt, str_type_id))
                            .collect(),
                        is_slice: true,
                        type_id: span_id,
                    },
                );
                TraceWriter::register_call(&mut *writer, fn_id, vec![]);
                TraceWriter::register_return(&mut *writer, NONE_VALUE);
                // The message as an io_event tagged `L1Message:<from>` in
                // its metadata.  The text starts with the same tag, as a
                // StarkNet event's text does, so a reader that shows only
                // the text still sees what the record is.
                let metadata = format!("L1Message:{from_address}");
                let content = format!("{metadata} to={to} payload=[{}]", payload.join(", "));
                TraceWriter::register_special_event(
                    &mut *writer,
                    EventLogKind::EvmEvent,
                    &metadata,
                    &content,
                );
            }
        }
    }

    TraceWriter::finish_writing_trace_events(&mut *writer).map_err(|e| eyre!("{e}"))?;
    writer
        .write_meta_dat("codetracer-cairo-recorder")
        .map_err(|e| eyre!("{e}"))?;
    writer.close().map_err(|e| eyre!("{e}"))?;

    Ok(())
}

// ---------------------------------------------------------------------------
// On-chain transaction replay infrastructure (M5)
// ---------------------------------------------------------------------------

/// Client for communicating with a StarkNet JSON-RPC node.
///
/// Used to fetch transaction traces via `starknet_traceTransaction`.
#[derive(Debug, Clone)]
pub struct StarknetRpcClient {
    /// The URL of the StarkNet JSON-RPC endpoint (e.g. `https://free-rpc.nethermind.io/mainnet-juno`).
    pub rpc_url: String,
}

impl StarknetRpcClient {
    /// Create a new RPC client pointing at the given endpoint.
    pub fn new(rpc_url: &str) -> Self {
        Self {
            rpc_url: rpc_url.to_string(),
        }
    }

    /// Fetch a transaction trace from the StarkNet node.
    ///
    /// Calls `starknet_traceTransaction` via JSON-RPC over HTTP using
    /// [`ureq`] (blocking, no async runtime).  The response is parsed
    /// into a [`TransactionTrace`] via [`TransactionTrace::from_json`]
    /// so the live and offline (`--trace-file`) paths share the same
    /// JSON schema contract.
    ///
    /// `tx_hash` is forwarded as the single positional parameter of the
    /// JSON-RPC `params` array — matching the
    /// [StarkNet JSON-RPC trace API](https://github.com/starkware-libs/starknet-specs).
    pub fn trace_transaction(&self, tx_hash: &str) -> Result<TransactionTrace> {
        let request_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "starknet_traceTransaction",
            "params": [tx_hash],
        });

        let response = ureq::post(&self.rpc_url)
            .set("Content-Type", "application/json")
            .send_json(&request_body)
            .map_err(|e| {
                eyre!(
                    "starknet_traceTransaction request to {} failed: {e}",
                    self.rpc_url
                )
            })?;

        let body = response
            .into_string()
            .with_context(|| format!("failed to read RPC response body from {}", self.rpc_url))?;

        // Surface JSON-RPC errors directly so callers see the upstream
        // node's error code / message rather than a generic parse
        // failure.
        if let Ok(envelope) = serde_json::from_str::<serde_json::Value>(&body) {
            if let Some(err) = envelope.get("error") {
                return Err(eyre!(
                    "starknet_traceTransaction returned JSON-RPC error: {err}"
                ));
            }
        }

        TransactionTrace::from_json(&body)
    }

    /// Fetch the [`ContractClass`] currently deployed at `contract_address`
    /// at the given `block_id` (e.g. `"latest"`, `"pending"`, or a
    /// `{ "block_number": N }` / `{ "block_hash": "0x..." }` JSON
    /// object) via `starknet_getClassAt`.
    ///
    /// Only Cairo 1+ Sierra classes are supported — the JSON-RPC
    /// response for a Cairo 0 deprecated class lacks the
    /// `sierra_program` field and will fail to deserialise into
    /// [`SierraContractClass`].  This matches the recorder's stance
    /// that the local re-execution path runs against Sierra (the only
    /// dialect [`SierraCasmRunner`] handles).
    pub fn get_class_at(
        &self,
        block_id: &serde_json::Value,
        contract_address: &str,
    ) -> Result<SierraContractClass> {
        let request_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "starknet_getClassAt",
            "params": [block_id, contract_address],
        });

        let response = ureq::post(&self.rpc_url)
            .set("Content-Type", "application/json")
            .send_json(&request_body)
            .map_err(|e| {
                eyre!(
                    "starknet_getClassAt request to {} failed: {e}",
                    self.rpc_url
                )
            })?;

        let body = response
            .into_string()
            .with_context(|| format!("failed to read RPC response body from {}", self.rpc_url))?;

        let envelope: serde_json::Value = serde_json::from_str(&body)
            .with_context(|| "failed to parse starknet_getClassAt response as JSON")?;

        if let Some(err) = envelope.get("error") {
            return Err(eyre!("starknet_getClassAt returned JSON-RPC error: {err}"));
        }

        let result = envelope
            .get("result")
            .ok_or_else(|| eyre!("starknet_getClassAt response missing 'result' field"))?;

        // Reject Cairo 0 deprecated classes early: they carry a
        // `program` field instead of `sierra_program` and the Sierra
        // re-execution path cannot consume them.
        if result.get("program").is_some() && result.get("sierra_program").is_none() {
            return Err(eyre!(
                "contract at {contract_address} is a Cairo 0 deprecated class — \
                 the recorder's local re-execution path supports Sierra (Cairo 1+) only"
            ));
        }

        serde_json::from_value::<SierraContractClass>(result.clone())
            .with_context(|| "failed to parse starknet_getClassAt result as Sierra ContractClass")
    }
}

/// Re-export of the upstream Cairo Sierra `ContractClass` type so
/// downstream callers don't have to depend on
/// `cairo-lang-starknet-classes` directly.
pub type SierraContractClass = cairo_lang_starknet_classes::contract_class::ContractClass;

/// Represents the execution invocation within a StarkNet transaction trace,
/// corresponding to the `execute_invocation` field from `starknet_traceTransaction`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationTrace {
    pub contract_address: String,
    pub entry_point_selector: String,
    #[serde(default)]
    pub calldata: Vec<String>,
    #[serde(default)]
    pub caller_address: String,
    #[serde(default)]
    pub result: Vec<String>,
    #[serde(default)]
    pub calls: Vec<InvocationTrace>,
    #[serde(default)]
    pub events: Vec<InvocationEvent>,
    #[serde(default)]
    pub messages: Vec<serde_json::Value>,
}

/// An event emitted during an invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationEvent {
    pub keys: Vec<String>,
    pub data: Vec<String>,
}

/// A single storage entry within a state diff.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageEntry {
    pub key: String,
    pub value: String,
}

/// Storage diffs for a single contract address.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageDiff {
    pub address: String,
    pub storage_entries: Vec<StorageEntry>,
}

/// Nonce update for a contract.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NonceUpdate {
    pub contract_address: String,
    pub nonce: String,
}

/// The state diff produced by executing a transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateDiff {
    #[serde(default)]
    pub storage_diffs: Vec<StorageDiff>,
    #[serde(default)]
    pub nonces: Vec<NonceUpdate>,
    #[serde(default)]
    pub deployed_contracts: Vec<serde_json::Value>,
    #[serde(default)]
    pub deprecated_declared_classes: Vec<serde_json::Value>,
    #[serde(default)]
    pub declared_classes: Vec<serde_json::Value>,
    #[serde(default)]
    pub replaced_classes: Vec<serde_json::Value>,
}

/// A StarkNet transaction trace as returned by `starknet_traceTransaction`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionTrace {
    /// The transaction type (e.g. "INVOKE", "DEPLOY_ACCOUNT", "DECLARE").
    #[serde(rename = "type")]
    pub tx_type: String,

    /// The top-level execution invocation.
    pub execute_invocation: InvocationTrace,

    /// State changes produced by the transaction.
    #[serde(default)]
    pub state_diff: Option<StateDiff>,
}

impl TransactionTrace {
    /// Parse a [`TransactionTrace`] from a JSON string.
    ///
    /// Accepts either the bare result object or a full JSON-RPC response
    /// envelope (with `{ "result": ... }`).
    pub fn from_json(json: &str) -> Result<Self> {
        // Try parsing as a full JSON-RPC response first.
        #[derive(Deserialize)]
        struct RpcResponse {
            result: TransactionTrace,
        }

        if let Ok(resp) = serde_json::from_str::<RpcResponse>(json) {
            return Ok(resp.result);
        }

        // Fall back to parsing the bare object.
        serde_json::from_str(json).with_context(|| "failed to parse TransactionTrace JSON")
    }
}

/// Configuration for replaying a StarkNet transaction.
#[derive(Debug, Clone)]
pub struct ReplayConfig {
    /// Transaction hash to replay.
    pub tx_hash: String,

    /// StarkNet JSON-RPC endpoint URL.
    pub rpc_url: String,

    /// Optional directory containing contract source code for source-level
    /// tracing. When `None`, the replay will still produce a trace but
    /// without source-line mapping.
    pub source_dir: Option<PathBuf>,
}

/// The execution context reconstructed from a transaction trace.
///
/// Contains all the information needed to re-execute the transaction locally
/// with tracing enabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionContext {
    /// The contract address that was called.
    pub contract_address: String,

    /// The entry point selector (function identifier).
    pub entry_point_selector: String,

    /// The calldata passed to the entry point.
    pub calldata: Vec<String>,

    /// Storage state extracted from the transaction's state diff.
    /// Each entry is `(contract_address, key, value)`.
    pub storage_state: Vec<(String, String, String)>,
}

/// Reconstruct an [`ExecutionContext`] from a [`TransactionTrace`].
///
/// Extracts the contract address, entry point selector, calldata from the
/// top-level `execute_invocation`, and storage state from the `state_diff`.
pub fn reconstruct_execution_context(tx: &TransactionTrace) -> ExecutionContext {
    let invocation = &tx.execute_invocation;

    let mut storage_state = Vec::new();
    if let Some(ref diff) = tx.state_diff {
        for storage_diff in &diff.storage_diffs {
            for entry in &storage_diff.storage_entries {
                storage_state.push((
                    storage_diff.address.clone(),
                    entry.key.clone(),
                    entry.value.clone(),
                ));
            }
        }
    }

    ExecutionContext {
        contract_address: invocation.contract_address.clone(),
        entry_point_selector: invocation.entry_point_selector.clone(),
        calldata: invocation.calldata.clone(),
        storage_state,
    }
}

/// Entry point for the `replay` CLI subcommand.
///
/// Fetches a transaction trace from a StarkNet node and reconstructs the
/// execution context. The actual re-execution with tracing is a placeholder
/// for now — it requires a running node and contract artifacts.
pub fn replay_transaction(config: &ReplayConfig) -> Result<ExecutionContext> {
    let client = StarknetRpcClient::new(&config.rpc_url);

    eprintln!("Fetching trace for tx {} ...", config.tx_hash);
    let trace = client.trace_transaction(&config.tx_hash)?;

    let ctx = reconstruct_execution_context(&trace);

    eprintln!("Reconstructed execution context:");
    eprintln!("  contract: {}", ctx.contract_address);
    eprintln!("  selector: {}", ctx.entry_point_selector);
    eprintln!("  calldata: {:?}", ctx.calldata);
    eprintln!("  storage entries: {}", ctx.storage_state.len());

    if let Some(ref src) = config.source_dir {
        eprintln!("  source dir: {}", src.display());
    }

    Ok(ctx)
}

// ---------------------------------------------------------------------------
// M5: write a CTFS trace bundle from a fetched on-chain transaction trace.
// ---------------------------------------------------------------------------
//
// The M5 vision is "fetch on-chain tx → re-execute locally with
// CodeTracer tracing".  Three components were originally outstanding:
//
//   1. Class-hash resolution: given a contract address, call
//      `starknet_getClassAt` to fetch the Sierra (or deprecated Cairo 0)
//      compiled class.  *Implemented* via [`StarknetRpcClient::get_class_at`]
//      using `ureq` (blocking JSON-RPC).
//   2. Block-context reconstruction: build a `BlockContext` carrying the
//      original tx's block number, timestamp, gas price, and caller
//      address.  *Still partial*: the on-chain
//      `starknet_traceTransaction` response does not surface block-level
//      fields, so the local re-execution path runs against the runner's
//      default Starknet state (sufficient for stateless re-execution of
//      pure functions, lossy for state-dependent calls).
//   3. Local execution via `SierraCasmRunner` against the fetched class
//      with the original calldata + preloaded storage state.
//      *Implemented* via [`reexecute_entry_point`] which extracts the
//      Sierra program from the fetched class, looks up the entry point
//      by selector, and invokes the runner with the calldata felts.
//      The runner's `relocated_trace` is not yet routed back through
//      the `tracer.rs` step/call pipeline — wiring that would unlock
//      per-Sierra-instruction granularity in the produced CTFS bundle.
//      The current path keeps the per-invocation granularity from the
//      on-chain trace JSON and additionally validates that the fetched
//      class can be locally re-invoked end-to-end without panicking.
//
// [`write_replay_trace`] (below) walks the already-fetched
// [`TransactionTrace`] (call tree, calldata, events, storage diffs) and
// emits a CodeTracer CTFS bundle directly from that — the same on-disk
// shape as `record` / `trace-starknet`.  This is end-to-end useful
// today: a user can record a real on-chain tx and load the resulting
// `.ct` in CodeTracer without a Cairo toolchain.
//
// TODO(M5-followup-2): route the SierraCasmRunner `relocated_trace`
// through the existing `CairoTracer` step/call/return pipeline so the
// produced CTFS bundle gains per-Sierra-instruction granularity.  The
// current [`reexecute_entry_point`] runs the entry point but discards
// the relocated trace — a follow-up should diff the runner's memory /
// trace_entries against the source map (`source_map.rs`) and emit
// matching `register_step` / `register_call` / `register_return`
// records via [`TraceWriter`].

/// Walk a [`TransactionTrace`]'s invocation tree (DFS) and emit a CTFS
/// trace bundle into `out_dir`.
///
/// The bundle is written as the canonical multi-stream `.ct` container
/// plus `trace_metadata.json` / `trace_paths.json` sidecars, mirroring
/// the output of the `record` and `trace-starknet` subcommands.
///
/// Each invocation in the tree produces a Call/Return frame named
/// `<contract_address>::<entry_point_selector>`, with calldata felts
/// staged as canonical call args (`calldata0`, `calldata1`, …) and one
/// `Step` event per invocation.  Nested `calls` are walked recursively
/// so the on-chain call depth is preserved in the trace.
///
/// Storage diffs from the transaction's `state_diff` surface as
/// `EventLogKind::Write` special events at the top level after the
/// invocation walk — they are post-tx state, not per-call effects, so
/// pinning them to the post-walk position keeps the call-tree shape
/// faithful to the on-chain ordering.
///
/// Emitted events from each invocation surface as
/// `EventLogKind::EvmEvent` special events inside the invocation's
/// frame (mirroring the `write_starknet_trace` contract for the
/// snforge `Event` arm).
///
/// `tx_hash` is recorded in the trace's path name so the output bundle
/// is identifiable as belonging to a specific on-chain transaction.
pub fn write_replay_trace(tx_hash: &str, trace: &TransactionTrace, out_dir: &Path) -> Result<()> {
    // Use the tx hash as the synthetic "program path" — there is no
    // local source file for an on-chain transaction.  Downstream
    // consumers display this in the trace metadata, and it gives the
    // bundle a stable identity tied to the tx itself.
    let synthetic_path = PathBuf::from(format!("starknet-tx://{}", tx_hash));

    let format = TraceEventsFileFormat::Ctfs;
    let program_str = synthetic_path.to_string_lossy();
    let mut writer = create_trace_writer(&program_str, &[], format);

    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("cannot create output dir: {}", out_dir.display()))?;

    let events_path = out_dir.join("trace.ctfs");

    TraceWriter::begin_writing_trace_events(&mut *writer, &events_path)
        .map_err(|e| eyre!("{e}"))?;

    // FU-Column-Aware-Nav-Cairo: enable column-aware mode and register
    // the synthetic path (no source on disk, so empty per-line table
    // — the writer treats this as "no per-line data" and columns on
    // this path surface as `None` at replay time).  Matters because
    // the `meta.dat` bit needs to be set unconditionally for the
    // replay-navigation flag to advertise itself to downstream tools.
    TraceWriter::enable_column_aware_steps(&mut *writer);
    // M-capability-flags: see sibling call site above.
    writer.enable_column_breakpoints_support();
    writer.enable_column_motions_support();
    let _ = TraceWriter::register_path_with_line_lengths(&mut *writer, &synthetic_path, &[]);

    TraceWriter::start(&mut *writer, &synthetic_path, Line(1));

    let str_type_id = TraceWriter::ensure_type_id(&mut *writer, TypeKind::String, "felt252");

    // Walk the invocation tree DFS, emitting a Call/Step/Return per
    // invocation.  `line` is a synthetic counter assigned in invocation
    // visit order — the invocation tree is the only structure we have
    // (no source-line mapping for an on-chain tx).
    let mut line_counter: u32 = 1;
    write_invocation(
        &mut *writer,
        &synthetic_path,
        &trace.execute_invocation,
        str_type_id,
        &mut line_counter,
    );

    // Storage diffs are post-tx state — emit them as Write special
    // events after the invocation walk so the call tree stays clean.
    if let Some(ref state_diff) = trace.state_diff {
        for storage_diff in &state_diff.storage_diffs {
            for entry in &storage_diff.storage_entries {
                let metadata = "StorageWrite";
                let content = format!("{}:{}={}", storage_diff.address, entry.key, entry.value);
                TraceWriter::register_special_event(
                    &mut *writer,
                    EventLogKind::Write,
                    metadata,
                    &content,
                );
            }
        }
    }

    TraceWriter::finish_writing_trace_events(&mut *writer).map_err(|e| eyre!("{e}"))?;
    writer
        .write_meta_dat("codetracer-cairo-recorder")
        .map_err(|e| eyre!("{e}"))?;
    writer.close().map_err(|e| eyre!("{e}"))?;

    Ok(())
}

/// DFS helper for `write_replay_trace`: emit a Call/Step/Return frame
/// for one invocation, then recurse into its nested `calls`.
///
/// The Call frame's name is `<contract>::<selector>`, calldata felts
/// are staged as `calldata{N}` args, and the invocation's emitted
/// events surface as `EventLogKind::EvmEvent` special events inside
/// the frame so the on-chain call → event ordering is preserved.
fn write_invocation(
    writer: &mut dyn TraceWriter,
    synthetic_path: &Path,
    invocation: &InvocationTrace,
    str_type_id: codetracer_trace_types::TypeId,
    line_counter: &mut u32,
) {
    let line = *line_counter;
    *line_counter += 1;

    // FU-Column-Aware-Nav-Cairo: synthetic per-invocation line counter
    // — no source column to surface for an on-chain replay.
    TraceWriter::register_step_with_column(writer, synthetic_path, Line(line as i64), None);

    let name = format!(
        "{}::{}",
        invocation.contract_address, invocation.entry_point_selector
    );
    let fn_id = TraceWriter::ensure_function_id(writer, &name, synthetic_path, Line(1));

    // Stage caller / contract / selector / each calldata felt as args.
    let _ = TraceWriter::arg(
        writer,
        "caller",
        str_value(&invocation.caller_address, str_type_id),
    );
    let _ = TraceWriter::arg(
        writer,
        "contract",
        str_value(&invocation.contract_address, str_type_id),
    );
    let _ = TraceWriter::arg(
        writer,
        "selector",
        str_value(&invocation.entry_point_selector, str_type_id),
    );
    for (idx, item) in invocation.calldata.iter().enumerate() {
        let _ = TraceWriter::arg(
            writer,
            &format!("calldata{idx}"),
            str_value(item, str_type_id),
        );
    }

    TraceWriter::register_call(writer, fn_id, vec![]);

    // Surface the invocation's emitted events inside the frame so the
    // call → event ordering matches the on-chain trace.
    for event in &invocation.events {
        let metadata = format!("StarknetEvent:{}", invocation.contract_address);
        let content = format!(
            "{metadata} keys=[{}] data=[{}]",
            event.keys.join(", "),
            event.data.join(", "),
        );
        TraceWriter::register_special_event(writer, EventLogKind::EvmEvent, &metadata, &content);
    }

    // Recurse into nested invocations BEFORE the return — this preserves
    // on-chain call depth in the trace's call/return nesting.
    for nested in &invocation.calls {
        write_invocation(writer, synthetic_path, nested, str_type_id, line_counter);
    }

    // Surface the result felts as a string-typed return record so the
    // top-of-call-stack value is recoverable.  Multiple felts collapse
    // into a single comma-joined string — the typed multi-felt encoding
    // would require a Sequence type registered against felt252, which
    // is overkill for the M5 minimum.
    let return_record = if invocation.result.is_empty() {
        NONE_VALUE
    } else {
        str_value(&invocation.result.join(","), str_type_id)
    };
    TraceWriter::register_return(writer, return_record);
}

/// Count the total number of invocations in a [`TransactionTrace`]'s
/// call tree (DFS).  Exposed for test-pinning the Call/Step/Return
/// counts emitted by [`write_replay_trace`] without re-walking the
/// invocation tree in test code.
pub fn count_invocations(trace: &TransactionTrace) -> usize {
    fn walk(invocation: &InvocationTrace) -> usize {
        let mut total = 1;
        for nested in &invocation.calls {
            total += walk(nested);
        }
        total
    }
    walk(&trace.execute_invocation)
}

/// Count the total number of emitted events across every invocation
/// in a [`TransactionTrace`]'s call tree (DFS).  Exposed for test
/// pinning of the per-invocation `EventLogKind::EvmEvent` count.
pub fn count_events(trace: &TransactionTrace) -> usize {
    fn walk(invocation: &InvocationTrace) -> usize {
        let mut total = invocation.events.len();
        for nested in &invocation.calls {
            total += walk(nested);
        }
        total
    }
    walk(&trace.execute_invocation)
}

/// Count the total number of storage-diff entries across every
/// contract in a [`TransactionTrace`]'s state diff.  Exposed for test
/// pinning of the post-walk `EventLogKind::Write` count.
pub fn count_storage_entries(trace: &TransactionTrace) -> usize {
    let Some(ref state_diff) = trace.state_diff else {
        return 0;
    };
    state_diff
        .storage_diffs
        .iter()
        .map(|d| d.storage_entries.len())
        .sum()
}

// ---------------------------------------------------------------------------
// M5 follow-up: local re-execution of a fetched Sierra contract class.
// ---------------------------------------------------------------------------

/// Outcome of locally re-executing a Starknet entry point against a
/// fetched [`SierraContractClass`].
///
/// `gas_counter` mirrors the runner's post-execution gas value; `value`
/// is the entry point's [`RunResultValue`] (Success / Panic) carrying
/// the returned felt vector or panic payload.  These two together pin
/// the runner-side outcome the integration test asserts against.
#[derive(Debug, Clone)]
pub struct ReexecutionResult {
    /// Remaining gas reported by [`SierraCasmRunner`] after the entry
    /// point returned.  `None` when the runner did not track gas.
    pub gas_counter: Option<starknet_types_core::felt::Felt>,
    /// The entry point's return value, as classified by the runner.
    pub value: cairo_lang_runner::RunResultValue,
}

/// Locate the [`ContractEntryPoint`] in `class.entry_points_by_type`
/// matching `selector`.
///
/// Searches `external`, `l1_handler`, then `constructor` in that
/// order.  `selector` is accepted as a `0x`-prefixed (or bare) hex
/// string — matching the on-chain `entry_point_selector` form
/// surfaced by `starknet_traceTransaction`.
pub fn find_entry_point<'a>(
    class: &'a SierraContractClass,
    selector: &str,
) -> Result<&'a cairo_lang_starknet_classes::contract_class::ContractEntryPoint> {
    let bare = selector.strip_prefix("0x").unwrap_or(selector);
    let needle = num_bigint::BigUint::parse_bytes(bare.as_bytes(), 16)
        .ok_or_else(|| eyre!("entry-point selector is not a valid hex string: {selector}"))?;

    let groups = [
        ("external", &class.entry_points_by_type.external),
        ("l1_handler", &class.entry_points_by_type.l1_handler),
        ("constructor", &class.entry_points_by_type.constructor),
    ];

    for (_kind, group) in groups {
        if let Some(ep) = group.iter().find(|ep| ep.selector == needle) {
            return Ok(ep);
        }
    }

    Err(eyre!(
        "no entry point with selector {selector} found in class \
         (external: {}, l1_handler: {}, constructor: {})",
        class.entry_points_by_type.external.len(),
        class.entry_points_by_type.l1_handler.len(),
        class.entry_points_by_type.constructor.len(),
    ))
}

/// Re-execute the entry point identified by `(class, selector)` locally
/// using [`SierraCasmRunner`], passing `calldata` as the entry point's
/// felt252 arguments.
///
/// Steps:
///   1. Extract the Sierra program from the fetched contract class via
///      [`SierraContractClass::extract_sierra_program`] (with debug
///      info so function names round-trip back to source).
///   2. Build a [`SierraCasmRunner`] with default Starknet contracts
///      info / no profiler.
///   3. Look up the entry point in the program by `function_idx`
///      (resolved from the selector against
///      [`ContractEntryPoints`]).
///   4. Convert each calldata felt (accepted as `0x`-prefixed or bare
///      decimal) into a [`cairo_lang_runner::Arg`] and invoke
///      [`SierraCasmRunner::run_function_with_starknet_context`] with
///      a fresh [`StarknetState`].
///
/// **Limitations** (tracked in the M5 module-level comment):
///   - The runner runs against an empty Starknet state; storage reads
///     issued by the entry point will see default-zero values.  Pre-
///     loading the trace's `state_diff` into the runner's
///     `StarknetState` is the next milestone.
///   - The returned [`ReexecutionResult`] discards the runner's
///     `relocated_trace`.  Routing it back through the
///     `tracer.rs` step/call pipeline (so the produced CTFS bundle
///     gains per-Sierra-instruction granularity) is the M5 follow-up
///     2 task documented above.
pub fn reexecute_entry_point(
    class: &SierraContractClass,
    selector: &str,
    calldata: &[String],
) -> Result<ReexecutionResult> {
    use cairo_lang_runner::{Arg, SierraCasmRunner, StarknetState};
    use cairo_lang_utils::ordered_hash_map::OrderedHashMap;

    let entry_point = find_entry_point(class, selector)?;
    let function_idx = entry_point.function_idx;

    let extracted = class
        .extract_sierra_program(true)
        .map_err(|e| eyre!("failed to extract Sierra program from class: {e:?}"))?;

    let function = extracted
        .program
        .funcs
        .get(function_idx)
        .ok_or_else(|| {
            eyre!(
                "entry-point function_idx {function_idx} out of range \
                 (program has {} functions)",
                extracted.program.funcs.len()
            )
        })?
        .clone();

    let runner = SierraCasmRunner::new(extracted.program, None, OrderedHashMap::default(), None)
        .map_err(|e| eyre!("failed to build SierraCasmRunner: {e}"))?;

    let mut args: Vec<Arg> = Vec::with_capacity(calldata.len());
    for item in calldata {
        let felt =
            parse_felt(item).with_context(|| format!("failed to parse calldata felt: {item}"))?;
        args.push(Arg::Value(felt));
    }

    let result = runner
        .run_function_with_starknet_context(&function, args, None, StarknetState::default())
        .map_err(|e| eyre!("local entry-point re-execution failed: {e}"))?;

    Ok(ReexecutionResult {
        gas_counter: result.gas_counter,
        value: result.value,
    })
}

/// Parse a felt252 from either a `0x`-prefixed hex string or a bare
/// decimal string.  Used to convert on-chain calldata felts into
/// [`Felt252`] runner arguments.
fn parse_felt(s: &str) -> Result<starknet_types_core::felt::Felt> {
    use starknet_types_core::felt::Felt;
    if let Some(hex) = s.strip_prefix("0x") {
        Felt::from_hex(&format!("0x{hex}")).map_err(|e| eyre!("invalid hex felt {s}: {e}"))
    } else {
        Felt::from_dec_str(s).map_err(|e| eyre!("invalid decimal felt {s}: {e}"))
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sample_entries() -> Vec<TraceEntry> {
        vec![
            TraceEntry::ContractCall {
                caller: "0x1".to_string(),
                callee: "0x2".to_string(),
                selector: "increase_balance".to_string(),
                calldata: vec!["42".to_string()],
                visibility: String::new(),
                self_kind: String::new(),
                dispatcher_trait: String::new(),
                class_hash: String::new(),
            },
            TraceEntry::StorageRead {
                contract: "0x2".to_string(),
                key: "balance".to_string(),
                map_keys: vec![],
                address: String::new(),
                value: "0".to_string(),
            },
            TraceEntry::StorageWrite {
                contract: "0x2".to_string(),
                key: "balance".to_string(),
                map_keys: vec![],
                address: String::new(),
                old_value: "0".to_string(),
                new_value: "42".to_string(),
            },
            TraceEntry::Event {
                contract: "0x2".to_string(),
                keys: vec!["BalanceIncreased".to_string()],
                data: vec!["0x1".to_string(), "42".to_string()],
                abi: None,
            },
        ]
    }

    #[test]
    fn test_trace_entry_serialization_roundtrip() {
        let entries = sample_entries();
        let json = serde_json::to_string_pretty(&SnforgeTrace {
            test_name: "test_increase".to_string(),
            contract_address: "0x1".to_string(),
            entries: entries.clone(),
        })
        .unwrap();

        let parsed: SnforgeTrace = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.entries, entries);
    }

    #[test]
    fn test_parse_snforge_trace_from_file() {
        let trace_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test-programs/starknet/mock_trace.json");
        let entries = parse_snforge_trace(&trace_path).unwrap();

        assert!(!entries.is_empty(), "mock trace should have entries");

        // First entry should be a contract call.
        assert!(
            matches!(&entries[0], TraceEntry::ContractCall { .. }),
            "first entry should be a ContractCall, got: {:?}",
            entries[0]
        );
    }

    #[test]
    fn test_convert_contract_call() {
        let entries = vec![TraceEntry::ContractCall {
            caller: "0x1".to_string(),
            callee: "0x2".to_string(),
            selector: "transfer".to_string(),
            calldata: vec!["0x3".to_string(), "100".to_string()],
            visibility: String::new(),
            self_kind: String::new(),
            dispatcher_trait: String::new(),
            class_hash: String::new(),
        }];

        let events = convert_snforge_trace(&entries);

        // Should produce: Step, Call, Variable(caller), Variable(callee),
        // Variable(selector), Variable(calldata), Return
        assert_eq!(events.len(), 7);
        assert!(matches!(events[0], TraceEvent::Step { line: 1 }));
        assert!(matches!(&events[1], TraceEvent::Call { name } if name == "0x2::transfer"));
        assert!(matches!(&events[2], TraceEvent::Variable { name, .. } if name == "caller"));
        assert!(matches!(&events[3], TraceEvent::Variable { name, .. } if name == "callee"));
        assert!(matches!(&events[4], TraceEvent::Variable { name, .. } if name == "selector"));
        assert!(matches!(&events[5], TraceEvent::Variable { name, value }
            if name == "calldata" && value == "[0x3, 100]"));
        assert!(matches!(events[6], TraceEvent::Return));
    }

    #[test]
    fn test_convert_storage_read() {
        let entries = vec![TraceEntry::StorageRead {
            contract: "0x2".to_string(),
            key: "balance".to_string(),
            map_keys: vec![],
            address: String::new(),
            value: "500".to_string(),
        }];

        let events = convert_snforge_trace(&entries);

        assert_eq!(events.len(), 5);
        assert!(matches!(events[0], TraceEvent::Step { line: 1 }));
        assert!(matches!(&events[1], TraceEvent::Call { name } if name == "0x2::storage_read"));
        assert!(matches!(&events[2], TraceEvent::Variable { name, value }
            if name == "key" && value == "balance"));
        assert!(matches!(&events[3], TraceEvent::Variable { name, value }
            if name == "value" && value == "500"));
        assert!(matches!(events[4], TraceEvent::Return));
    }

    #[test]
    fn test_convert_storage_write() {
        let entries = vec![TraceEntry::StorageWrite {
            contract: "0x2".to_string(),
            key: "balance".to_string(),
            map_keys: vec![],
            address: String::new(),
            old_value: "500".to_string(),
            new_value: "600".to_string(),
        }];

        let events = convert_snforge_trace(&entries);

        assert_eq!(events.len(), 6);
        assert!(matches!(&events[1], TraceEvent::Call { name } if name == "0x2::storage_write"));
        assert!(matches!(&events[3], TraceEvent::Variable { name, value }
            if name == "old_value" && value == "500"));
        assert!(matches!(&events[4], TraceEvent::Variable { name, value }
            if name == "new_value" && value == "600"));
    }

    #[test]
    fn test_convert_event() {
        let entries = vec![TraceEntry::Event {
            contract: "0x2".to_string(),
            keys: vec!["Transfer".to_string()],
            data: vec!["0x1".to_string(), "0x3".to_string(), "100".to_string()],
            abi: None,
        }];

        let events = convert_snforge_trace(&entries);

        assert_eq!(events.len(), 5);
        assert!(matches!(&events[1], TraceEvent::Call { name } if name == "0x2::emit_event"));
        assert!(matches!(&events[2], TraceEvent::Variable { name, value }
            if name == "event_keys" && value == "[Transfer]"));
        assert!(matches!(&events[3], TraceEvent::Variable { name, value }
            if name == "event_data" && value == "[0x1, 0x3, 100]"));
    }

    #[test]
    fn test_convert_l1_message() {
        let entries = vec![TraceEntry::L1Message {
            from_address: "0xfeed".to_string(),
            to_address: "0x1234".to_string(),
            payload: vec!["0x0".to_string(), "7".to_string()],
        }];

        let events = convert_snforge_trace(&entries);

        assert_eq!(
            events,
            vec![
                TraceEvent::Step { line: 1 },
                TraceEvent::Call {
                    name: "0xfeed::send_message_to_l1_syscall".to_string()
                },
                TraceEvent::Variable {
                    name: "to_address".to_string(),
                    value: "0x0000000000000000000000000000000000001234".to_string()
                },
                TraceEvent::Variable {
                    name: "payload".to_string(),
                    value: "[0x0, 7]".to_string()
                },
                TraceEvent::Return,
            ]
        );
    }

    #[test]
    fn test_convert_storage_map_entry_names_its_key() {
        let entries = vec![TraceEntry::StorageWrite {
            contract: "0xcafe".to_string(),
            key: "balances".to_string(),
            map_keys: vec!["0xa11ce".to_string()],
            address: "0x208f".to_string(),
            old_value: "0".to_string(),
            new_value: "100".to_string(),
        }];
        let events = convert_snforge_trace(&entries);
        assert_eq!(
            events[2],
            TraceEvent::Variable {
                name: "key".to_string(),
                value: "balances[0xa11ce]".to_string()
            }
        );
    }

    #[test]
    fn test_convert_struct_syscall_keeps_its_fields() {
        let entries = vec![TraceEntry::Syscall {
            name: "get_block_info".to_string(),
            return_kind: "struct".to_string(),
            return_value: String::new(),
            return_type: "BlockInfo".to_string(),
            return_fields: vec![
                SyscallField {
                    name: "block_number".to_string(),
                    kind: "u64".to_string(),
                    value: "812345".to_string(),
                },
                SyscallField {
                    name: "sequencer_address".to_string(),
                    kind: "address".to_string(),
                    value: "0x1176".to_string(),
                },
            ],
            args: vec![],
        }];

        let events = convert_snforge_trace(&entries);

        assert_eq!(
            events,
            vec![
                TraceEvent::Step { line: 1 },
                TraceEvent::Call {
                    name: "get_block_info".to_string()
                },
                TraceEvent::Variable {
                    name: "return_kind".to_string(),
                    value: "struct".to_string()
                },
                TraceEvent::Variable {
                    name: "return_value".to_string(),
                    value: "BlockInfo { block_number: 812345, sequencer_address: 0x1176 }"
                        .to_string()
                },
                TraceEvent::Return,
            ]
        );
    }

    #[test]
    fn test_unsigned_record_switches_to_bigint_past_i64() {
        let t = codetracer_trace_types::TypeId(7);
        assert_eq!(unsigned_record(5, t), ValueRecord::Int { i: 5, type_id: t });
        assert_eq!(
            unsigned_record(i64::MAX as u128, t),
            ValueRecord::Int {
                i: i64::MAX,
                type_id: t
            }
        );
        assert_eq!(
            unsigned_record(i64::MAX as u128 + 1, t),
            ValueRecord::BigInt {
                b: vec![0x80, 0, 0, 0, 0, 0, 0, 0],
                negative: false,
                type_id: t
            }
        );
        assert_eq!(
            unsigned_record(u128::MAX, t),
            ValueRecord::BigInt {
                b: vec![0xff; 16],
                negative: false,
                type_id: t
            }
        );
    }

    #[test]
    fn test_parse_syscall_scalar_kinds() {
        assert_eq!(
            parse_syscall_scalar("u64", "0x10"),
            Ok(SyscallValue::U64(16))
        );
        assert_eq!(
            parse_syscall_scalar("u64", "18446744073709551616"),
            Err("\"18446744073709551616\" is not a u64".to_string())
        );
        assert_eq!(
            parse_syscall_scalar("address", "0xABC"),
            Ok(SyscallValue::Address(format!("0x{:0>64}", "abc")))
        );
        assert_eq!(
            parse_syscall_scalar("address", "0xg"),
            Err("\"0xg\" is not an address".to_string())
        );
        assert_eq!(
            parse_syscall_scalar("bool", "FALSE"),
            Ok(SyscallValue::Bool(false))
        );
        assert_eq!(
            parse_syscall_scalar("weird", "x"),
            Ok(SyscallValue::Other("x".to_string()))
        );
        // Decimal is decimal for every kind, addresses included.
        assert_eq!(
            parse_syscall_scalar("address", "4660"),
            Ok(SyscallValue::Address(format!("0x{:0>64}", "1234")))
        );
        // A contract address is below 2**251 - 256.
        assert_eq!(
            parse_syscall_scalar(
                "address",
                "0x7ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff00"
            ),
            Err(
                "\"0x7ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff00\" \
                 is not an address"
                    .to_string()
            )
        );
        assert_eq!(
            parse_syscall_scalar("u64", "+5"),
            Err("\"+5\" is not a u64".to_string())
        );
        assert_eq!(
            parse_syscall_scalar("felt252", "0x534e5f4d41494e"),
            Ok(SyscallValue::Felt("0x534e5f4d41494e".to_string()))
        );
        assert_eq!(
            parse_syscall_scalar("felt252", "zz"),
            Err("\"zz\" is not a felt252".to_string())
        );
    }

    #[test]
    fn test_felt_bytes() {
        let felt = |hex: &str| {
            let mut b = [0u8; 32];
            let digits = format!("{hex:0>64}");
            for (i, byte) in b.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&digits[2 * i..2 * i + 2], 16).unwrap();
            }
            b
        };
        assert_eq!(felt_bytes("0x10"), Some(felt("10")));
        assert_eq!(felt_bytes("0X10"), Some(felt("10")));
        assert_eq!(felt_bytes("16"), Some(felt("10")));
        assert_eq!(felt_bytes("0"), Some(felt("0")));
        // P - 1 is the largest felt; P is not one.
        let p_minus_1 = "0x0800000000000011000000000000000000000000000000000000000000000000";
        assert_eq!(
            felt_bytes(p_minus_1),
            Some(felt(
                "800000000000011000000000000000000000000000000000000000000000000"
            ))
        );
        assert_eq!(
            felt_bytes(
                "3618502788666131213697322783095070105623107215331596699973092056135872020481"
            ),
            None,
            "P in decimal"
        );
        assert_eq!(
            felt_bytes("0x800000000000011000000000000000000000000000000000000000000000001"),
            None,
            "P in hex"
        );
        for bad in ["", "0x", "+1", "-1", "1.5", "0xg", "ten", " 1"] {
            assert_eq!(felt_bytes(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn test_eth_address_20_bytes() {
        // Padded to 20 bytes, lower-cased, leading zeros allowed.
        assert_eq!(
            eth_address_20_bytes("0x1234").unwrap(),
            "0x0000000000000000000000000000000000001234"
        );
        assert_eq!(
            eth_address_20_bytes("0xAe0Ee0A63A2cE6BaeEFFE56e7714FB4EFE48D419").unwrap(),
            "0xae0ee0a63a2ce6baeeffe56e7714fb4efe48d419"
        );
        assert_eq!(
            eth_address_20_bytes("0x00ae0ee0a63a2ce6baeeffe56e7714fb4efe48d419").unwrap(),
            "0xae0ee0a63a2ce6baeeffe56e7714fb4efe48d419"
        );
        assert_eq!(
            eth_address_20_bytes("0x0").unwrap(),
            "0x0000000000000000000000000000000000000000"
        );
        // Without `0x` the address is decimal, as every felt in the trace.
        assert_eq!(
            eth_address_20_bytes("4660").unwrap(),
            "0x0000000000000000000000000000000000001234"
        );
        assert_eq!(
            eth_address_20_bytes("1461501637330902918203684832716283019655932542975").unwrap(),
            "0xffffffffffffffffffffffffffffffffffffffff",
            "2**160 - 1"
        );
        for bad in ["1461501637330902918203684832716283019655932542976", "+4660"] {
            assert!(eth_address_20_bytes(bad).is_err(), "{bad}");
        }
        // Wider than 160 bits, not hex, or no digits: refused.
        for bad in [
            "0x1ae0ee0a63a2ce6baeeffe56e7714fb4efe48d419",
            "0xzz",
            "0x",
            "",
        ] {
            let err = eth_address_20_bytes(bad).expect_err(bad);
            assert_eq!(
                err.to_string(),
                format!("l1_message to_address: {bad:?} is not a 20-byte Ethereum address")
            );
        }
    }

    #[test]
    fn test_convert_full_trace() {
        let entries = sample_entries();
        let events = convert_snforge_trace(&entries);

        // Each entry produces at least Step + Call + Return (3 events minimum).
        assert!(
            events.len() >= 12,
            "full trace should produce at least 12 events, got {}",
            events.len()
        );

        // Verify line numbers increment.
        let step_lines: Vec<u32> = events
            .iter()
            .filter_map(|e| match e {
                TraceEvent::Step { line } => Some(*line),
                _ => None,
            })
            .collect();
        assert_eq!(step_lines, vec![1, 2, 3, 4]);

        // Verify all four entry types produced calls.
        let call_names: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                TraceEvent::Call { name } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert!(call_names.contains(&"0x2::increase_balance"));
        assert!(call_names.contains(&"0x2::storage_read"));
        assert!(call_names.contains(&"0x2::storage_write"));
        assert!(call_names.contains(&"0x2::emit_event"));
    }

    #[test]
    fn test_convert_empty_trace() {
        let events = convert_snforge_trace(&[]);
        assert!(events.is_empty());
    }

    #[test]
    fn test_contract_call_no_calldata() {
        let entries = vec![TraceEntry::ContractCall {
            caller: "0x1".to_string(),
            callee: "0x2".to_string(),
            selector: "get_balance".to_string(),
            calldata: vec![],
            visibility: String::new(),
            self_kind: String::new(),
            dispatcher_trait: String::new(),
            class_hash: String::new(),
        }];

        let events = convert_snforge_trace(&entries);
        // Without calldata: Step, Call, caller, callee, selector, Return (6 events)
        assert_eq!(events.len(), 6);
    }

    // -----------------------------------------------------------------------
    // On-chain replay tests (M5)
    // -----------------------------------------------------------------------

    #[test]
    fn test_parse_mock_tx_trace() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test-programs/starknet/mock_tx_trace.json");
        let content = std::fs::read_to_string(&path).unwrap();
        let trace = TransactionTrace::from_json(&content).unwrap();

        assert_eq!(trace.tx_type, "INVOKE");
        assert_eq!(
            trace.execute_invocation.contract_address,
            "0x049d36570d4e46f48e99674bd3fcc84644ddd6b96f7c741b1562b82f9e004dc7"
        );
        assert_eq!(
            trace.execute_invocation.entry_point_selector,
            "0x0083afd3f4caedc6eebf44246fe54e38c95e3179a5ec9ea81740eca5b482d12e"
        );
        assert_eq!(trace.execute_invocation.calldata.len(), 3);
        assert_eq!(trace.execute_invocation.calls.len(), 1);
        assert!(trace.state_diff.is_some());
    }

    #[test]
    fn test_reconstruct_execution_context() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test-programs/starknet/mock_tx_trace.json");
        let content = std::fs::read_to_string(&path).unwrap();
        let trace = TransactionTrace::from_json(&content).unwrap();

        let ctx = reconstruct_execution_context(&trace);

        assert_eq!(
            ctx.contract_address,
            "0x049d36570d4e46f48e99674bd3fcc84644ddd6b96f7c741b1562b82f9e004dc7"
        );
        assert_eq!(
            ctx.entry_point_selector,
            "0x0083afd3f4caedc6eebf44246fe54e38c95e3179a5ec9ea81740eca5b482d12e"
        );
        assert_eq!(
            ctx.calldata,
            vec![
                "0x03e85bfbb8e2a42b7bead9e88e9a1b19dbccf661471061807292120462396ec9",
                "0x0de0b6b3a7640000",
                "0x00"
            ]
        );
        // Two storage entries from the state diff
        assert_eq!(ctx.storage_state.len(), 2);
        assert_eq!(
            ctx.storage_state[0],
            (
                "0x049d36570d4e46f48e99674bd3fcc84644ddd6b96f7c741b1562b82f9e004dc7".to_string(),
                "0x0110e2f729c9c2b988559994a3daccd838cf548bb3859e0468e075e62687e555".to_string(),
                "0x0de0b6b3a7640000".to_string(),
            )
        );
    }

    #[test]
    fn test_reconstruct_context_no_state_diff() {
        let trace = TransactionTrace {
            tx_type: "INVOKE".to_string(),
            execute_invocation: InvocationTrace {
                contract_address: "0xabc".to_string(),
                entry_point_selector: "0xdef".to_string(),
                calldata: vec!["0x1".to_string()],
                caller_address: "0x0".to_string(),
                result: vec![],
                calls: vec![],
                events: vec![],
                messages: vec![],
            },
            state_diff: None,
        };

        let ctx = reconstruct_execution_context(&trace);
        assert_eq!(ctx.contract_address, "0xabc");
        assert_eq!(ctx.entry_point_selector, "0xdef");
        assert_eq!(ctx.calldata, vec!["0x1"]);
        assert!(ctx.storage_state.is_empty());
    }

    #[test]
    fn test_transaction_trace_from_bare_json() {
        // Test parsing without the JSON-RPC envelope.
        let bare = r#"{
            "type": "INVOKE",
            "execute_invocation": {
                "contract_address": "0x1",
                "entry_point_selector": "0x2",
                "calldata": ["0x3"],
                "caller_address": "0x0",
                "result": [],
                "calls": [],
                "events": [],
                "messages": []
            }
        }"#;

        let trace = TransactionTrace::from_json(bare).unwrap();
        assert_eq!(trace.tx_type, "INVOKE");
        assert_eq!(trace.execute_invocation.contract_address, "0x1");
    }

    #[test]
    fn test_starknet_rpc_client_new() {
        let client = StarknetRpcClient::new("https://example.com/rpc");
        assert_eq!(client.rpc_url, "https://example.com/rpc");
    }

    #[test]
    fn test_replay_config_creation() {
        let config = ReplayConfig {
            tx_hash: "0xabc123".to_string(),
            rpc_url: "https://example.com/rpc".to_string(),
            source_dir: Some(PathBuf::from("/tmp/sources")),
        };
        assert_eq!(config.tx_hash, "0xabc123");
        assert_eq!(config.rpc_url, "https://example.com/rpc");
        assert_eq!(config.source_dir, Some(PathBuf::from("/tmp/sources")));
    }

    #[test]
    fn test_invocation_nested_calls() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test-programs/starknet/mock_tx_trace.json");
        let content = std::fs::read_to_string(&path).unwrap();
        let trace = TransactionTrace::from_json(&content).unwrap();

        // The mock trace has one nested call.
        let nested = &trace.execute_invocation.calls;
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].events.len(), 1);
        assert_eq!(nested[0].events[0].keys.len(), 1);
        assert_eq!(nested[0].events[0].data.len(), 4);
    }
}
