//! Letting the agent (or the user) decide how long a real server stays up.
//!
//! Every server gets one extra tool (unless `"lifetime_tool": false` in servers.json),
//! `mcp_lazy_lifetime`, answered by mcp-lazy itself:
//! * `extend` keeps the server up for at least N more minutes (at most
//!   `MAX_EXTEND`), even if it goes idle;
//! * `stop` stops it now (the next call starts a fresh one);
//! * `status` says whether it runs and when it would stop.
//!
//! `mcp-lazy keep NAME DURATION` and `mcp-lazy stop NAME` do the same from a terminal.

use serde_json::{Value, json};
use std::time::{Duration, Instant};

pub const TOOL: &str = "mcp_lazy_lifetime";
pub const MAX_EXTEND: Duration = Duration::from_secs(4 * 3600);

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Keep the server up until at least now + this; zero clears an earlier extension.
    Extend(Duration),
    Stop,
    Status,
}

impl Action {
    /// From the tool's arguments.
    pub fn from_args(args: &Value) -> Result<Action, String> {
        match args.get("action").and_then(Value::as_str) {
            Some("extend") => {
                let minutes = args
                    .get("minutes")
                    .and_then(Value::as_u64)
                    .ok_or("`extend` needs `minutes`, a whole number from 1 to 240")?;
                if !(1..=MAX_EXTEND.as_secs() / 60).contains(&minutes) {
                    return Err(format!("`minutes` must be between 1 and {}", MAX_EXTEND.as_secs() / 60));
                }
                Ok(Action::Extend(Duration::from_secs(minutes * 60)))
            }
            Some("stop") => Ok(Action::Stop),
            Some("status") | None => Ok(Action::Status),
            Some(other) => Err(format!("unknown action {other:?}: use extend, stop or status")),
        }
    }
}

/// What one server's lifetime looks like right now.
pub struct State {
    pub running: bool,
    pub pid: Option<u32>,
    pub last: Option<Instant>,
    pub in_flight: usize,
    pub idle_timeout: Option<Duration>,
    pub keep_until: Option<Instant>,
}

fn human(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        s if s < 90 => format!("{s} s"),
        s if s < 5400 => format!("{} min", (s + 30) / 60),
        s => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
    }
}

impl State {
    /// When the server would stop on its own, if ever.
    pub fn stops_in(&self) -> Option<Duration> {
        if !self.running {
            return None;
        }
        let now = Instant::now();
        let idle_at = self.idle_timeout.map(|t| self.last.unwrap_or(now) + t)?;
        let at = match self.keep_until {
            Some(k) if k > idle_at => k,
            _ => idle_at,
        };
        Some(at.saturating_duration_since(now))
    }

    pub fn describe(&self, name: &str) -> String {
        let kept = self.keep_until.and_then(|k| k.checked_duration_since(Instant::now())).filter(|d| !d.is_zero());
        let mut s = if self.running {
            let pid = self.pid.map(|p| format!(" (pid {p})")).unwrap_or_default();
            match self.stops_in() {
                Some(d) => format!("{name} is running{pid}; it stops in about {} unless it is used", human(d)),
                None => format!("{name} is running{pid}; it does not stop on its own while this session is open"),
            }
        } else {
            format!("{name} is not running; the next call starts it")
        };
        if let Some(k) = kept {
            s.push_str(&format!(". It is kept up for at least {} more", human(k)));
        }
        if self.in_flight > 0 {
            s.push_str(&format!(". {} call(s) in progress", self.in_flight));
        }
        s.push('.');
        s
    }
}

/// Apply an action to one server's state. Returns the text for the caller and
/// whether the live server must be stopped now.
pub fn apply(name: &str, st: &mut State, action: &Action) -> Result<(String, bool), String> {
    match action {
        Action::Status => Ok((st.describe(name), false)),
        Action::Extend(d) if d.is_zero() => {
            st.keep_until = None;
            Ok((format!("{name}: extension cleared. {}", st.describe(name)), false))
        }
        Action::Extend(d) => {
            let d = (*d).min(MAX_EXTEND);
            let until = Instant::now() + d;
            st.keep_until = Some(st.keep_until.map_or(until, |k| k.max(until)));
            Ok((st.describe(name), false))
        }
        Action::Stop => {
            if !st.running {
                return Ok((format!("{name} was not running."), false));
            }
            if st.in_flight > 0 {
                return Err(format!("{name} has {} call(s) in progress; stop it after they finish", st.in_flight));
            }
            st.keep_until = None;
            Ok((
                format!(
                    "{name} stopped. Anything it held in memory and had not saved is gone; the next call starts it again."
                ),
                true,
            ))
        }
    }
}

/// The tool's definition. `servers` is the hub's list of servers it can act on.
pub fn tool_def(servers: Option<&[String]>) -> Value {
    let mut props = json!({
        "action": {
            "type": "string",
            "enum": ["extend", "stop", "status"],
            "description": "extend: keep the server running for at least `minutes` more, even when idle. \
    stop: stop it now to free memory; anything it holds unsaved is lost. status: is it running, and when would it stop?"
        },
        "minutes": {
            "type": "integer",
            "minimum": 1,
            "maximum": MAX_EXTEND.as_secs() / 60,
            "description": "For extend: how many minutes from now to keep it up."
        }
    });
    let mut required = vec!["action"];
    if let Some(list) = servers {
        props["server"] = json!({"type": "string", "enum": list, "description": "Which server."});
        required.push("server");
    }
    let target = if servers.is_some() { "one of the hub's servers" } else { "this MCP server" };
    json!({
        "name": TOOL,
        "description": format!(
            "Control how long {target} keeps running (provided by mcp-lazy, not by the server). \
    mcp-lazy stops an idle server after a while to save memory, which loses whatever it holds in memory \
    (open documents, unsaved work). Before a pause in work that has unsaved state, call extend; \
    when you are done with it, save and call stop."
        ),
        "inputSchema": {"type": "object", "properties": props, "required": required},
        "annotations": {"title": "mcp-lazy: server lifetime", "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false}
    })
}

/// The paragraph added to a server's instructions.
pub fn instructions_note(idle: Option<Duration>) -> String {
    match idle {
        Some(t) => format!(
            "mcp-lazy runs this server on demand and stops it after {} without use; it then loses anything \
unsaved. Use the `{TOOL}` tool to keep it running longer (extend) or to stop it when you are done (stop).",
            human(t)
        ),
        None => format!(
            "mcp-lazy runs this server on demand. Use the `{TOOL}` tool to stop it when you are done (stop), \
which frees its memory and loses anything unsaved."
        ),
    }
}

pub fn text_result(text: &str, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

/// `90m`, `2h`, `45s`, `1h30m`, or a bare number of minutes; `0` or `off` clears.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim().to_lowercase();
    if s == "off" || s == "0" {
        return Ok(Duration::ZERO);
    }
    if let Ok(m) = s.parse::<u64>() {
        return Ok(Duration::from_secs(m * 60));
    }
    let mut total = 0u64;
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let n: u64 = num.parse().map_err(|_| format!("bad duration {s:?}"))?;
        num.clear();
        total += n * match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return Err(format!("bad duration {s:?}: use h, m or s, e.g. 90m or 2h")),
        };
    }
    if !num.is_empty() {
        return Err(format!("bad duration {s:?}: add a unit, e.g. 90m or 2h"));
    }
    Ok(Duration::from_secs(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(running: bool, idle_ago: u64, timeout: Option<u64>, keep: Option<u64>) -> State {
        let now = Instant::now();
        State {
            running,
            pid: Some(1),
            last: Some(now - Duration::from_secs(idle_ago)),
            in_flight: 0,
            idle_timeout: timeout.map(Duration::from_secs),
            keep_until: keep.map(|k| now + Duration::from_secs(k)),
        }
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("45").unwrap(), Duration::from_secs(2700));
        assert_eq!(parse_duration("off").unwrap(), Duration::ZERO);
        assert!(parse_duration("3d").is_err());
        assert!(parse_duration("1h30").is_err());
    }

    #[test]
    fn extension_pushes_back_the_stop() {
        assert!(state(true, 0, Some(60), None).stops_in().unwrap() <= Duration::from_secs(60));
        assert!(state(true, 0, Some(60), Some(600)).stops_in().unwrap() > Duration::from_secs(590));
        assert_eq!(state(true, 0, None, Some(600)).stops_in(), None);
        assert_eq!(state(false, 0, Some(60), None).stops_in(), None);
    }

    #[test]
    fn actions() {
        let mut s = state(true, 0, Some(60), None);
        let (_, stop) = apply("x", &mut s, &Action::Extend(Duration::from_secs(600))).unwrap();
        assert!(!stop && s.keep_until.is_some());
        let (_, stop) = apply("x", &mut s, &Action::Stop).unwrap();
        assert!(stop && s.keep_until.is_none());
        s.in_flight = 1;
        assert!(apply("x", &mut s, &Action::Stop).is_err());
        assert_eq!(
            Action::from_args(&json!({"action": "extend", "minutes": 30})).unwrap(),
            Action::Extend(Duration::from_secs(1800))
        );
        assert!(Action::from_args(&json!({"action": "extend", "minutes": 999})).is_err());
        assert!(Action::from_args(&json!({"action": "extend"})).is_err());
    }
}
