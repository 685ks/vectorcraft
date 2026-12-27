//! `script.run`: a JavaScript file run over the command registry (File › Scripts › Other Script…).
//!
//! The script runs in boa, a pure-Rust JavaScript engine, with a small API of its own (this is not
//! the reference app's document model; `script.check` reports what a script written for that uses):
//!
//! ```js
//! var r = app.run("shape.rectangle", {x: 10, y: 10, width: 100, height: 50});
//! app.run("paint.setFill", {color: "#E04020", ids: [r.id]});
//! console.log("made", JSON.stringify(r));
//! ```
//!
//! - `app.run(id, params?)` runs a command, exactly as the menus, MCP and the control channel do,
//!   and returns its result. A failing command throws an `Error` the script may catch.
//! - `app.commands()` lists the commands (`{id, label, params}`), `app.document()` is
//!   `document.json` and `app.info()` is `document.info` (`null` with no document open).
//! - `console.log(…)`, `alert(…)` and `print(…)` add a line to the script's output.
//!
//! The whole script is ONE undo step in each document it edits, like `command.batch`: an uncaught
//! error rolls everything back, documents included. It is journaled as the `command.batch` of the
//! commands it ran, so replaying the journal needs no script. Scripts can't run scripts or batches.
//!
//! Untrusted input: the source is capped at [`MAX_SOURCE`], loops at [`MAX_LOOP_ITERATIONS`]
//! iterations, recursion at [`MAX_RECURSION`] calls and the commands a script runs at
//! [`MAX_STEPS`], so a runaway script ends with an error instead of hanging the app. The script
//! has no file or network access of its own: only what commands do (each through the same checks
//! as everywhere else).

use std::cell::RefCell;

use boa_engine::{Context, JsNativeError, JsResult, JsString, JsValue, NativeFunction, Source, js_string};
use serde_json::{Value, json};

use super::*;
use crate::EngineError;

/// Largest script source run.
pub const MAX_SOURCE: usize = 4 << 20;
/// Iterations any one loop may make.
pub const MAX_LOOP_ITERATIONS: u64 = 10_000_000;
/// Deepest call nesting.
pub const MAX_RECURSION: usize = 400;
/// Commands one script may run.
pub const MAX_STEPS: usize = 100_000;
/// Lines of output kept.
const MAX_OUTPUT_LINES: usize = 10_000;

/// The extensions of the scripts File › Scripts › Other Script… offers.
pub const EXTS: &[&str] = &["js"];

const PRELUDE: &str = r#"
var app = Object.freeze({
  run: function (id, params) {
    var p = (params === undefined || params === null) ? "{}" : JSON.stringify(params);
    return JSON.parse(__vc_run(String(id), p));
  },
  commands: function () { return JSON.parse(__vc_commands()); },
  document: function () { return JSON.parse(__vc_query("document.json")); },
  info: function () { return JSON.parse(__vc_query("document.info")); }
});
var __vc_line = function (args) {
  var parts = [];
  for (var i = 0; i < args.length; i++) {
    var a = args[i];
    parts.push(typeof a === "string" ? a : (a !== null && typeof a === "object" ? JSON.stringify(a) : String(a)));
  }
  __vc_print(parts.join(" "));
};
var console = Object.freeze({
  log: function () { __vc_line(arguments); },
  info: function () { __vc_line(arguments); },
  warn: function () { __vc_line(arguments); },
  error: function () { __vc_line(arguments); }
});
function alert(m) { __vc_line([m]); }
function print() { __vc_line(arguments); }
"#;

pub fn specs() -> Vec<CommandSpec> {
    vec![cmd!(
        query "script.run",
        "Run Script",
        [],
        None,
        "{path? | source?: the script's text, name?: shown in errors (default: the path's file name), label?: the undo step's name (default: Script)} run a JavaScript script over the commands (File › Scripts › Other Script…): `app.run(id, params?)` runs a command and returns its result (throws on failure), `app.commands()`, `app.document()` (document.json), `app.info()` (document.info), `console.log` / `alert` / `print` write output. The whole script is ONE undo step in each document it edits and an uncaught error rolls everything back (as command.batch); journaled as the command.batch of what it ran. Caps: 4 MiB of source, 10,000,000 iterations a loop, 400 nested calls, 100,000 commands → {result: the last expression's value as JSON, output: [lines], commands: count}",
        always,
        run
    )]
}

/// A script's run, reached by its natives while it holds the session.
struct Run {
    session: Session,
    label: String,
    output: Vec<String>,
    steps: Vec<Value>,
}

thread_local! {
    static RUN: RefCell<Option<Run>> = const { RefCell::new(None) };
}

/// The shape of the host functions scripts call.
type NativeFn = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

fn with_run<T>(f: impl FnOnce(&mut Run) -> std::result::Result<T, String>) -> std::result::Result<T, String> {
    RUN.with(|r| match r.try_borrow_mut() {
        Ok(mut g) => g.as_mut().map_or_else(|| Err("scripts can't run scripts".to_string()), f),
        Err(_) => Err("scripts can't run scripts".to_string()),
    })
}

fn throw(msg: impl Into<String>) -> boa_engine::JsError {
    JsNativeError::error().with_message(msg.into()).into()
}

fn arg(args: &[JsValue], i: usize, ctx: &mut Context) -> JsResult<String> {
    Ok(args.get(i).cloned().unwrap_or_default().to_string(ctx)?.to_std_string_escaped())
}

fn js_str(s: &str) -> JsValue {
    JsValue::from(JsString::from(s))
}

/// `__vc_run(id, paramsJson)` → the result as JSON text.
fn native_run(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let id = arg(args, 0, ctx)?;
    let params: Value = serde_json::from_str(&arg(args, 1, ctx)?).map_err(|e| throw(format!("{id}: bad parameters: {e}")))?;
    if matches!(id.as_str(), "script.run" | "command.batch" | "action.batch") {
        return Err(throw(format!("scripts can't run {id}")));
    }
    let r = with_run(|run| {
        if run.steps.len() >= MAX_STEPS {
            return Err("a script may run at most 100,000 commands".to_string());
        }
        let s = &mut run.session;
        if s.active().is_some() {
            s.begin_interaction(&run.label).map_err(|e| e.to_string())?;
        }
        let (v, noted) = s.execute_step(&id, &params).map_err(|e| format!("{id}: {e}"))?;
        run.steps.push(json!({ "command": id, "params": noted }));
        Ok(v)
    });
    r.map(|v| js_str(&v.to_string())).map_err(throw)
}

/// `__vc_query(id)` → a read-only command's result as JSON text (`null` with no document open).
fn native_query(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let id = arg(args, 0, ctx)?;
    if !matches!(id.as_str(), "document.json" | "document.info") {
        return Err(throw(format!("{id} is not a query scripts read")));
    }
    let r = with_run(|run| {
        Ok(if run.session.active().is_some() { run.session.execute(&id, &json!({})).map_err(|e| e.to_string())? } else { Value::Null })
    });
    r.map(|v| js_str(&v.to_string())).map_err(throw)
}

/// `__vc_commands()` → the command list as JSON text.
fn native_commands(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let list: Vec<Value> = command_specs().iter().map(|c| json!({ "id": c.id, "label": c.label, "params": c.params })).collect();
    Ok(js_str(&Value::Array(list).to_string()))
}

/// `__vc_print(line)`.
fn native_print(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let line = arg(args, 0, ctx)?;
    let r = with_run(|run| {
        if run.output.len() < MAX_OUTPUT_LINES {
            run.output.push(line);
        }
        Ok(())
    });
    r.map(|()| JsValue::undefined()).map_err(throw)
}

/// Run `source` in a fresh context → the last expression's value as JSON, or the script's error.
fn eval(source: &str, name: &str) -> std::result::Result<Value, String> {
    let mut ctx = Context::default();
    let limits = ctx.runtime_limits_mut();
    limits.set_loop_iteration_limit(MAX_LOOP_ITERATIONS);
    limits.set_recursion_limit(MAX_RECURSION);
    let natives: [(JsString, usize, NativeFn); 4] = [
        (js_string!("__vc_run"), 2, native_run),
        (js_string!("__vc_query"), 1, native_query),
        (js_string!("__vc_commands"), 0, native_commands),
        (js_string!("__vc_print"), 1, native_print),
    ];
    for (n, len, f) in natives {
        ctx.register_global_callable(n, len, NativeFunction::from_fn_ptr(f)).map_err(|e| e.to_string())?;
    }
    ctx.eval(Source::from_bytes(PRELUDE)).map_err(|e| format!("script prelude: {e}"))?;
    let v = ctx.eval(Source::from_bytes(source)).map_err(|e| format!("{name}: {e}"))?;
    if v.is_undefined() {
        return Ok(Value::Null);
    }
    // A value JSON can't hold (a function, a cycle) is shown as its string.
    Ok(match v.to_json(&mut ctx) {
        Ok(Some(j)) => j,
        Ok(None) => Value::Null,
        Err(_) => v.to_string(&mut ctx).map(|s| Value::String(s.to_std_string_escaped())).unwrap_or(Value::Null),
    })
}

fn run(s: &mut Session, p: &Value) -> Result<Value> {
    let (source, name) = match (str_param(p, "source"), str_param(p, "path")) {
        (Some(src), _) => (src.to_string(), str_param(p, "name").unwrap_or("script").to_string()),
        (None, Some(path)) => {
            let bytes = super::fileio::read_file_head(path, MAX_SOURCE + 1)?;
            if bytes.len() > MAX_SOURCE {
                return Err(bad("script.run", "the script is larger than 4 MiB"));
            }
            let text = String::from_utf8(bytes).map_err(|_| bad("script.run", "the script is not UTF-8 text"))?;
            let name = str_param(p, "name")
                .map(str::to_string)
                .unwrap_or_else(|| std::path::Path::new(path).file_name().map_or_else(|| path.to_string(), |f| f.to_string_lossy().into_owned()));
            (text, name)
        }
        (None, None) => return Err(bad("script.run", "give `path` or `source`")),
    };
    if source.len() > MAX_SOURCE {
        return Err(bad("script.run", "the script is larger than 4 MiB"));
    }
    let label = str_param(p, "label").unwrap_or("Script").to_string();
    if RUN.with(|r| r.try_borrow().map_or(true, |g| g.is_some())) {
        return Err(bad("script.run", "scripts can't run scripts"));
    }
    // As command.batch: what an error rolls back besides the documents.
    let saved = (s.paint.clone(), s.fill_active, s.draw_mode, s.draw_inside, s.clipboard.clone(), s.untitled_counter);
    if s.active().is_some() {
        super::edit::settle_interaction(s)?;
    }
    let start = s.docs.clone();
    let active = s.active;
    s.batch_stash = Some(vec![]);
    // The script holds the session while it runs (its natives reach it through `RUN`).
    let session = std::mem::take(s);
    RUN.with(|r| *r.borrow_mut() = Some(Run { session, label: label.clone(), output: vec![], steps: vec![] }));
    // A panic in the engine must not leave the session behind in `RUN`: catch it, put the session
    // back and roll the documents back like any other failure.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| eval(&source, &name)))
        .unwrap_or_else(|_| Err("the script stopped on an internal error".to_string()));
    let Some(done) = RUN.with(|r| r.borrow_mut().take()) else {
        return Err(EngineError::Other("the script stopped on an internal error".into()));
    };
    *s = done.session;
    let stash = s.batch_stash.take().unwrap_or_default();
    let value = match result {
        Ok(v) => v,
        Err(e) => {
            super::fileio::batch::roll_back(s, start, &stash);
            s.active = active;
            (s.paint, s.fill_active, s.draw_mode, s.draw_inside, s.clipboard, s.untitled_counter) = saved;
            s.pending_paint = None;
            let mut msg = e;
            if !done.output.is_empty() {
                msg.push_str("\noutput:\n");
                msg.push_str(&done.output.join("\n"));
            }
            return Err(EngineError::Other(msg));
        }
    };
    s.remember_pending_paint();
    for st in &mut s.docs {
        if let Some(it) = st.interaction.take() {
            st.keep_interaction(it);
        }
    }
    let count = done.steps.len();
    if count > 0 {
        s.journal.push(("command.batch".into(), json!({ "label": label, "commands": done.steps })));
    }
    Ok(json!({ "result": value, "output": done.output, "commands": count }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::Session;

    fn new_doc() -> Session {
        let mut s = Session::new();
        s.execute("file.new", &json!({"width": 400, "height": 400})).unwrap();
        s
    }

    fn count(s: &Session) -> usize {
        s.doc().unwrap().doc.node_count()
    }

    #[test]
    fn a_script_runs_commands_as_one_undo_step_and_journals_them() {
        let mut s = new_doc();
        let before = count(&s);
        let undo = s.doc().unwrap().history.undo.len();
        let src = r##"
            var ids = [];
            for (var i = 0; i < 3; i++) {
                ids.push(app.run("shape.rectangle", {x: i * 60, y: 10, width: 50, height: 50}).id);
            }
            app.run("paint.setFill", {color: "#E04020", ids: ids});
            console.log("made", ids.length, {last: ids[2] > 0});
            alert("done");
            ({count: ids.length, info: app.info() !== null, listed: app.commands().some(function (c) { return c.id === "shape.ellipse"; })})
        "##;
        let r = s.execute("script.run", &json!({"source": src})).unwrap();
        assert_eq!(r["result"], json!({"count": 3, "info": true, "listed": true}));
        assert_eq!(r["output"], json!(["made 3 {\"last\":true}", "done"]));
        assert_eq!(r["commands"], 4);
        assert_eq!(count(&s), before + 3);
        // journaled as the batch of what it ran: replaying needs no script
        let (id, entry) = s.journal.last().unwrap().clone();
        assert_eq!(id, "command.batch");
        assert_eq!(entry["commands"].as_array().unwrap().len(), 4);
        assert_eq!(entry["commands"][0]["command"], "shape.rectangle");
        // one undo step for the whole script
        assert_eq!(s.doc().unwrap().history.undo.len(), undo + 1);
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!(count(&s), before);
    }

    #[test]
    fn an_uncaught_error_rolls_everything_back() {
        let mut s = new_doc();
        let before = (count(&s), s.doc().unwrap().history.undo.len(), s.journal.len());
        let src = r#"
            app.run("shape.rectangle", {x: 0, y: 0, width: 10, height: 10});
            console.log("one made");
            app.run("no.such.command", {});
        "#;
        let e = s.execute("script.run", &json!({"source": src, "name": "t.js"})).unwrap_err().to_string();
        assert!(e.contains("t.js") && e.contains("no.such.command") && e.contains("one made"), "{e}");
        assert_eq!((count(&s), s.doc().unwrap().history.undo.len(), s.journal.len()), before);
        // a caught failure is the script's to handle
        let r = s.execute("script.run", &json!({"source": "try { app.run('no.such.command') } catch (e) { 'caught' }"})).unwrap();
        assert_eq!(r["result"], "caught");
        // and a syntax error is an error, not a panic
        assert!(s.execute("script.run", &json!({"source": "var = ;"})).is_err());
    }

    #[test]
    fn runaway_and_nested_scripts_stop_with_an_error() {
        let mut s = new_doc();
        for src in [
            "while (true) {}",
            "function f() { return f(); } f();",
            "app.run('script.run', {source: '1'})",
            "app.run('command.batch', {commands: []})",
            "__vc_query('file.new')",
        ] {
            let e = s.execute("script.run", &json!({"source": src})).unwrap_err().to_string();
            assert!(!e.is_empty(), "{src}");
        }
        // the session is intact afterwards
        assert!(s.execute("shape.rectangle", &json!({"x": 0, "y": 0, "width": 5, "height": 5})).is_ok());
        assert!(s.execute("script.run", &json!({})).is_err());
    }

    #[test]
    fn a_script_runs_without_a_document_and_reads_a_file() {
        let mut s = Session::new();
        let r = s.execute("script.run", &json!({"source": "app.info() === null && app.document() === null"})).unwrap();
        assert_eq!(r["result"], true);
        let dir = std::env::temp_dir().join(format!("vc-script-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("new.js");
        std::fs::write(&path, "app.run('file.new', {width: 100, height: 100}); app.run('shape.ellipse', {x: 1, y: 1, width: 9, height: 9}).id > 0")
            .unwrap();
        let r = s.execute("script.run", &json!({"path": path.to_string_lossy()})).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(r["result"], true);
        assert!(s.doc().is_ok());
    }
}
