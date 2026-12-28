//! `wire-gold <Type>` reads one JSON value on stdin and prints, as hex, the bytes the daemon
//! writes for it; `wire-gold --decode <Type>` reads that hex back and prints the value as JSON.
//! JSON carries ids as strings, the binary wire as 16 raw bytes, so both directions go through
//! the typed value rather than re-encoding the JSON tree.

use std::io::Read;
use std::process::ExitCode;

use serde::de::DeserializeOwned;
use serde::Serialize;

fn encode<T: DeserializeOwned + Serialize>(input: &str) -> Result<String, String> {
    let value: T = serde_json::from_str(input).map_err(|e| format!("json: {e}"))?;
    let bytes = rmp_serde::to_vec_named(&value).map_err(|e| format!("msgpack: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn decode<T: DeserializeOwned + Serialize>(input: &str) -> Result<String, String> {
    let hex: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    if hex.len() % 2 != 0 {
        return Err("odd number of hex digits".into());
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|e| format!("hex: {e}")))
        .collect::<Result<Vec<u8>, String>>()?;
    let value: T = rmp_serde::from_slice(&bytes).map_err(|e| format!("msgpack: {e}"))?;
    serde_json::to_string_pretty(&value).map_err(|e| format!("json: {e}"))
}

macro_rules! types {
    ($decoding:expr, $name:expr, $input:expr, [$($ty:path),* $(,)?]) => {{
        let name: &str = $name;
        let names = [$(stringify!($ty).rsplit("::").next().unwrap_or_default()),*];
        let mut found = None;
        $(
            if found.is_none() && stringify!($ty).rsplit("::").next() == Some(name) {
                found = Some(if $decoding { decode::<$ty>($input) } else { encode::<$ty>($input) });
            }
        )*
        found.unwrap_or_else(|| Err(format!("unknown type {name}; known: {}", names.join(", "))))
    }};
}

fn run(decoding: bool, name: &str, input: &str) -> Result<String, String> {
    types!(
        decoding,
        name,
        input,
        [
            protocol::ClientMessage,
            protocol::DaemonMessage,
            protocol::Request,
            protocol::Response,
            protocol::DaemonEvent,
            protocol::Hello,
            protocol::HelloAck,
            protocol::HelloReject,
            protocol::ProtocolError,
            domain::Session,
            domain::Project,
            domain::Workspace,
            domain::TerminalSnapshot,
            domain::TerminalDelta,
        ]
    )
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (decoding, name) = match args.as_slice() {
        [flag, name] if flag == "--decode" => (true, name.as_str()),
        [name] => (false, name.as_str()),
        _ => {
            eprintln!("usage: wire-gold [--decode] <Type>  (value on stdin)");
            return ExitCode::from(2);
        }
    };
    let mut input = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut input) {
        eprintln!("stdin: {error}");
        return ExitCode::FAILURE;
    }
    match run(decoding, name, &input) {
        Ok(out) => {
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
