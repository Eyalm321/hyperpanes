//! `hyperpanes pane list` and `hyperpanes pane read`: read-only views of the running app's
//! panes, as a local client of the control API with the master token from `control.json` (the same
//! trust boundary as `hyperpanes devices`). Built for an agent or watchdog that has to see, unattended,
//! which prompt a pane shows: a plain program on PATH, so no helper script under a host config folder
//! is needed.
//!
//! Both only GET: `/state` for the panes, `/panes/{id}/output?mode=screen&tail=N` for a screen.
//! Nothing here types into a pane, answers a prompt or restarts one; the token is never printed.

use std::io;

use serde_json::Value;

use crate::control_cli;

const USAGE: &str = "\
usage: hyperpanes pane list [--json]
       hyperpanes pane read (<paneId>... | --all) [--tail N] [--match <word|word>] [--json]

  list   one row per pane: tab | label | id | status
  read   each pane's screen, its last N lines (default 20), with its status, whether it waits for
         input (awaitingInput) and whether an agent is working (busy); --match keeps the panes whose
         screen holds any of the |-separated words (case-blind). Read-only: nothing is typed.";

/// The screen lines `read` prints by default, and the most it asks for.
const DEFAULT_TAIL: usize = 20;
const MAX_TAIL: usize = 500;

pub fn wants_pane(argv: &[String]) -> bool {
    argv.get(1).map(|a| a == "pane").unwrap_or(false)
}

#[derive(Debug, PartialEq)]
enum Request {
    List { json: bool },
    Read(ReadArgs),
}

#[derive(Debug, PartialEq)]
struct ReadArgs {
    ids: Vec<String>,
    all: bool,
    tail: usize,
    words: Vec<String>,
    json: bool,
}

/// A pane id as the control API names it (`pane-<uuid>`, or a bare uuid): letters, digits, `-`,
/// `_` and `.` only, so it goes into the request path as written. An id of dots alone is no id:
/// URL parsing reads `.` and `..` as path segments (`/panes/../output` becomes `/output`).
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && !id.chars().all(|c| c == '.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn parse(argv: &[String]) -> Result<Request, String> {
    let rest = argv.get(3..).unwrap_or_default();
    match argv.get(2).map(String::as_str) {
        Some("list") => {
            let mut json = false;
            for arg in rest {
                match arg.as_str() {
                    "--json" => json = true,
                    other => return Err(format!("unknown option for `pane list`: {other}")),
                }
            }
            Ok(Request::List { json })
        }
        Some("read") => {
            let mut args = ReadArgs {
                ids: Vec::new(),
                all: false,
                tail: DEFAULT_TAIL,
                words: Vec::new(),
                json: false,
            };
            let mut at = 0;
            while at < rest.len() {
                let arg = rest[at].as_str();
                match arg {
                    "--all" => args.all = true,
                    "--json" => args.json = true,
                    "--tail" | "--match" => {
                        let value = rest
                            .get(at + 1)
                            .ok_or_else(|| format!("{arg} needs a value"))?;
                        if arg == "--tail" {
                            args.tail = value
                                .parse::<usize>()
                                .ok()
                                .filter(|n| (1..=MAX_TAIL).contains(n))
                                .ok_or_else(|| {
                                    format!("--tail takes 1 to {MAX_TAIL} lines, not {value}")
                                })?;
                        } else {
                            args.words = match_words(value);
                            if args.words.is_empty() {
                                return Err("--match needs at least one word".into());
                            }
                        }
                        at += 1;
                    }
                    id if valid_id(id) => args.ids.push(id.to_string()),
                    other => {
                        return Err(format!(
                            "not a pane id or an option of `pane read`: {other}"
                        ))
                    }
                }
                at += 1;
            }
            if args.all == !args.ids.is_empty() {
                return Err("`pane read` takes pane ids or --all, one of the two".into());
            }
            Ok(Request::Read(args))
        }
        _ => Err("`pane` takes `list` or `read`".into()),
    }
}

/// The `|`-separated words of a `--match` value, trimmed, empty ones left out.
fn match_words(value: &str) -> Vec<String> {
    value
        .split('|')
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// True when `text` holds any of `words`, case-blind; true for no words.
fn screen_matches(text: &str, words: &[String]) -> bool {
    let lower = text.to_lowercase();
    words.is_empty() || words.iter().any(|w| lower.contains(&w.to_lowercase()))
}

#[derive(Debug, PartialEq, Clone)]
struct PaneRow {
    tab: String,
    label: String,
    id: String,
    status: String,
}

/// Every pane of `/state`, in window, tab and pane order. `/state` gives every pane a `label` and
/// no pane title (`ControlPaneInfo`), so a missing label reads as empty.
fn pane_rows(state: &Value) -> Vec<PaneRow> {
    let text = |v: &Value, key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let list = |v: &Value, key: &str| {
        v.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let mut rows = Vec::new();
    for window in list(state, "windows") {
        for tab in list(&window, "tabs") {
            for pane in list(&tab, "panes") {
                rows.push(PaneRow {
                    tab: text(&tab, "title"),
                    label: text(&pane, "label"),
                    id: text(&pane, "id"),
                    status: text(&pane, "status"),
                });
            }
        }
    }
    rows
}

fn row_line(row: &PaneRow) -> String {
    format!("{} | {} | {} | {}", row.tab, row.label, row.id, row.status)
}

/// What `read` shows of one pane: the screen tail, or why it could not be read.
#[derive(Debug, PartialEq)]
struct Screen {
    row: PaneRow,
    status: String,
    awaiting: bool,
    busy: bool,
    output: String,
    error: Option<String>,
}

/// A screen from the `/panes/{id}/output?mode=screen` answer. An agent shows `esc to interrupt`
/// while it works (Claude Code's footer), read as busy.
fn screen_of(row: &PaneRow, body: &Value) -> Screen {
    let output = body
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Screen {
        row: row.clone(),
        status: body
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| row.status.clone()),
        awaiting: body
            .get("awaitingInput")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        busy: output.contains("esc to interrupt"),
        output,
        error: None,
    }
}

fn screen_header(screen: &Screen) -> String {
    format!(
        "---- {} | {} | {} | {} | awaitingInput={} | busy={}",
        screen.row.tab,
        screen.row.label,
        screen.row.id,
        screen.status,
        screen.awaiting,
        screen.busy
    )
}

fn screen_json(screen: &Screen) -> Value {
    serde_json::json!({
        "tab": screen.row.tab,
        "label": screen.row.label,
        "id": screen.row.id,
        "status": screen.status,
        "awaitingInput": screen.awaiting,
        "busy": screen.busy,
        "output": screen.output,
        "error": screen.error,
    })
}

fn get_json(conn: &control_cli::Conn, path: &str) -> Result<Value, String> {
    let url = format!("{}{path}", conn.base);
    let resp = conn
        .client
        .get(&url)
        .bearer_auth(&conn.token)
        .send()
        .map_err(|e| format!("GET {path}: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!(
            "GET {path}: server returned {status}: {}",
            resp.text().unwrap_or_default()
        ));
    }
    resp.json().map_err(|e| format!("GET {path}: {e}"))
}

/// `hyperpanes pane …`: exit 2 on a usage error, 1 when the control API cannot be reached.
pub fn run(argv: &[String]) -> io::Result<()> {
    let request = parse(argv).unwrap_or_else(|e| {
        eprintln!("{e}\n{USAGE}");
        std::process::exit(2);
    });
    let conn = control_cli::connect().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    match execute(&conn, &request) {
        Ok(text) => {
            print!("{text}");
            Ok(())
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

/// What a request prints, read through `conn`: GET `/state`, then each pane's screen for `read`.
/// A pane whose screen cannot be read shows why (`ERR …`) and the rest are still read.
fn execute(conn: &control_cli::Conn, request: &Request) -> Result<String, String> {
    let state = get_json(conn, "/state")?;
    let rows = pane_rows(&state);
    let mut out = String::new();
    match request {
        Request::List { json } => {
            if *json {
                let items: Vec<Value> = rows
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "tab": r.tab, "label": r.label, "id": r.id, "status": r.status,
                        })
                    })
                    .collect();
                out.push_str(&format!("{}\n", Value::Array(items)));
            } else {
                for row in &rows {
                    out.push_str(&format!("{}\n", row_line(row)));
                }
                out.push_str(&format!("total {}\n", rows.len()));
            }
        }
        Request::Read(args) => {
            let targets: Vec<PaneRow> = if args.all {
                rows
            } else {
                args.ids
                    .iter()
                    .map(|id| {
                        rows.iter()
                            .find(|r| &r.id == id)
                            .cloned()
                            .unwrap_or(PaneRow {
                                tab: String::new(),
                                label: String::new(),
                                id: id.clone(),
                                status: "unknown".into(),
                            })
                    })
                    .collect()
            };
            let mut screens = Vec::new();
            for row in &targets {
                let path = format!("/panes/{}/output?mode=screen&tail={}", row.id, args.tail);
                let screen = match get_json(conn, &path) {
                    Ok(body) => screen_of(row, &body),
                    Err(e) => Screen {
                        row: row.clone(),
                        status: row.status.clone(),
                        awaiting: false,
                        busy: false,
                        output: String::new(),
                        error: Some(e),
                    },
                };
                if screen.error.is_some() || screen_matches(&screen.output, &args.words) {
                    screens.push(screen);
                }
            }
            if args.json {
                let items = Value::Array(screens.iter().map(screen_json).collect());
                out.push_str(&format!("{items}\n"));
            } else {
                for screen in &screens {
                    out.push_str(&format!("{}\n", screen_header(screen)));
                    match &screen.error {
                        Some(e) => out.push_str(&format!("ERR {e}\n")),
                        None => {
                            out.push_str(&format!("{}\n", screen.output.trim_end_matches('\n')))
                        }
                    }
                }
                out.push_str(&format!("read {} shown {}\n", targets.len(), screens.len()));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_list_and_read_forms() {
        assert_eq!(
            parse(&argv(&["hyperpanes", "pane", "list"])),
            Ok(Request::List { json: false })
        );
        assert_eq!(
            parse(&argv(&["hyperpanes", "pane", "list", "--json"])),
            Ok(Request::List { json: true })
        );
        assert_eq!(
            parse(&argv(&["hyperpanes", "pane", "read", "pane-1", "p2"])),
            Ok(Request::Read(ReadArgs {
                ids: vec!["pane-1".into(), "p2".into()],
                all: false,
                tail: 20,
                words: vec![],
                json: false
            }))
        );
        assert_eq!(
            parse(&argv(&[
                "hyperpanes",
                "pane",
                "read",
                "--all",
                "--tail",
                "14",
                "--match",
                "limit| login |",
                "--json"
            ])),
            Ok(Request::Read(ReadArgs {
                ids: vec![],
                all: true,
                tail: 14,
                words: vec!["limit".into(), "login".into()],
                json: true
            }))
        );
    }

    #[test]
    fn refuses_bad_reads() {
        for bad in [
            vec!["hyperpanes", "pane"],
            vec!["hyperpanes", "pane", "write", "p1"],
            vec!["hyperpanes", "pane", "list", "--all"],
            vec!["hyperpanes", "pane", "read"],
            vec!["hyperpanes", "pane", "read", "--all", "p1"],
            vec!["hyperpanes", "pane", "read", "p1", "--tail"],
            vec!["hyperpanes", "pane", "read", "p1", "--tail", "0"],
            vec!["hyperpanes", "pane", "read", "p1", "--tail", "501"],
            vec!["hyperpanes", "pane", "read", "p1", "--match", " | "],
            vec!["hyperpanes", "pane", "read", "../state"],
            vec!["hyperpanes", "pane", "read", "p1?x=1"],
            vec!["hyperpanes", "pane", "read", ".."],
            vec!["hyperpanes", "pane", "read", "."],
            vec!["hyperpanes", "pane", "read", "..."],
            vec!["hyperpanes", "pane", "read", "p1", ".."],
            vec!["hyperpanes", "pane", "read", "--input", "p1"],
        ] {
            assert!(parse(&argv(&bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_the_pane_subcommand_is_wanted() {
        assert!(wants_pane(&argv(&["hyperpanes", "pane", "list"])));
        assert!(!wants_pane(&argv(&["hyperpanes", "panes"])));
        assert!(!wants_pane(&argv(&["hyperpanes"])));
    }

    #[test]
    fn reads_rows_from_state_in_order_with_a_missing_label_empty() {
        let state = serde_json::json!({
            "windows": [
                { "tabs": [
                    { "title": "goals", "panes": [
                        { "id": "pane-a", "label": "spec", "status": "running" },
                        { "id": "pane-b", "label": "worker 1", "subtitle": "g1: x", "status": "idle" }
                    ]},
                    { "title": "ops", "panes": [ { "id": "c-uuid", "status": "exited" } ] }
                ]}
            ]
        });
        let rows = pane_rows(&state);
        assert_eq!(rows.len(), 3);
        assert_eq!(row_line(&rows[0]), "goals | spec | pane-a | running");
        assert_eq!(row_line(&rows[1]), "goals | worker 1 | pane-b | idle");
        assert_eq!(row_line(&rows[2]), "ops |  | c-uuid | exited");
        assert!(pane_rows(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn reads_a_screen_and_matches_its_words_case_blind() {
        let row = PaneRow {
            tab: "goals".into(),
            label: "spec".into(),
            id: "pane-a".into(),
            status: "running".into(),
        };
        let output = "You've hit your limit\n> 1. Wait\n";
        let body = serde_json::json!({ "status": "idle", "output": output, "awaitingInput": true });
        let screen = screen_of(&row, &body);
        assert_eq!(
            screen_header(&screen),
            "---- goals | spec | pane-a | idle | awaitingInput=true | busy=false"
        );
        assert!(screen_matches(&screen.output, &match_words("LIMIT|login")));
        assert!(!screen_matches(&screen.output, &match_words("weekly")));
        assert!(screen_matches(&screen.output, &[]));
        let working = screen_of(
            &row,
            &serde_json::json!({ "output": "* Thinking (esc to interrupt)" }),
        );
        assert!(working.busy && !working.awaiting && working.status == "running");
        assert_eq!(
            screen_json(&screen)["awaitingInput"],
            serde_json::json!(true)
        );
    }

    /// A control server on loopback that answers `/state` and two panes' screens (one of them a
    /// 404), and records each request line and whether it carried the bearer token.
    fn mock_server(token: &'static str) -> (String, std::sync::mpsc::Receiver<(String, bool)>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut authed = false;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                        break;
                    }
                    authed |= header
                        .trim()
                        .eq_ignore_ascii_case(&format!("authorization: Bearer {token}"));
                }
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let (code, body) = if path == "/state" {
                    let panes = serde_json::json!([
                        { "id": "pane-a", "label": "spec", "status": "idle" },
                        { "id": "pane-b", "label": "worker", "status": "running" },
                        { "id": "pane-c", "label": "gone", "status": "exited" }
                    ]);
                    let tab = serde_json::json!({ "title": "goals", "panes": panes });
                    let state = serde_json::json!({ "windows": [ { "tabs": [tab] } ] });
                    ("200 OK", state.to_string())
                } else if path.starts_with("/panes/pane-a/output?mode=screen&tail=") {
                    let screen = "You've hit your limit\n> 1. Stop and wait for limit to reset\n";
                    (
                        "200 OK",
                        serde_json::json!({ "output": screen, "awaitingInput": true }).to_string(),
                    )
                } else if path.starts_with("/panes/pane-b/output?mode=screen&tail=") {
                    (
                        "200 OK",
                        serde_json::json!({ "output": "* Working (esc to interrupt)" }).to_string(),
                    )
                } else {
                    ("404 Not Found", "{\"error\":\"no such pane\"}".to_string())
                };
                tx.send((
                    format!(
                        "{} {path}",
                        line.split_whitespace().next().unwrap_or_default()
                    ),
                    authed,
                ))
                .unwrap();
                let mut stream = stream;
                let reply = format!(
                    "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        (base, rx)
    }

    #[test]
    fn reads_panes_through_the_control_api_with_gets_alone() {
        let (base, requests) = mock_server("t0k3n");
        let conn = control_cli::Conn {
            base,
            token: "t0k3n".into(),
            client: reqwest::blocking::Client::new(),
        };
        let list = execute(&conn, &Request::List { json: false }).unwrap();
        let rows = [
            "goals | spec | pane-a | idle",
            "goals | worker | pane-b | running",
            "goals | gone | pane-c | exited",
            "total 3",
        ];
        assert_eq!(list, format!("{}\n", rows.join("\n")));
        let args = ReadArgs {
            ids: vec![],
            all: true,
            tail: 14,
            words: match_words("limit"),
            json: false,
        };
        let read = execute(&conn, &Request::Read(args)).unwrap();
        let hit = "---- goals | spec | pane-a | idle | awaitingInput=true | busy=false\n";
        assert!(
            read.starts_with(&format!("{hit}You've hit your limit\n")),
            "{read}"
        );
        assert!(!read.contains("pane-b"), "{read}");
        let gone = "---- goals | gone | pane-c | exited | awaitingInput=false | busy=false\n";
        assert!(
            read.contains(&format!("{gone}ERR GET /panes/pane-c/output")),
            "{read}"
        );
        assert!(read.ends_with("read 3 shown 2\n"), "{read}");
        assert!(!list.contains("t0k3n") && !read.contains("t0k3n"));
        let seen: Vec<(String, bool)> = requests.try_iter().collect();
        assert_eq!(seen.len(), 5, "{seen:?}");
        assert!(
            seen.iter()
                .all(|(line, authed)| line.starts_with("GET /") && *authed),
            "{seen:?}"
        );
    }
}
