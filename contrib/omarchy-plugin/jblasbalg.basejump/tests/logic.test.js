// Checks the widget's decisions without a compositor or a daemon.
//
// Model.js is a QML library (`.pragma library`), so it is read and evaluated
// here rather than required: the pragma is dropped and the module wrapped.
const fs = require("fs");
const path = require("path");

const source = fs.readFileSync(path.join(__dirname, "..", "Model.js"), "utf8")
  .replace(/^\s*\.pragma\s+library\s*$/m, "");
const Model = new Function(source + "\nreturn {isOnline, isBusy, isConfirming, stateLabel, glyph, markOpacity, nextVoice, parseStatus};")();

let failures = 0;
function check(name, condition) {
  if (condition) return;
  failures++;
  console.error("FAIL " + name);
}

const t = (key) => key;

// Every state the daemon can report maps to a label and a mark.
check("offline is not online", Model.isOnline("offline") === false);
check("idle is online", Model.isOnline("idle") === true);
check("busy only while working", Model.isBusy("thinking") && Model.isBusy("acting") && !Model.isBusy("idle"));
check("confirming only on confirm", Model.isConfirming("confirm") && !Model.isConfirming("idle"));
check("offline label", Model.stateLabel("offline", true, false, t) === "state.offline");
check("confirm label even with mic off", Model.stateLabel("confirm", false, false, t) === "state.confirm");
check("armed idle reads listening", Model.stateLabel("idle", true, false, t) === "state.listening");
check("standby label", Model.stateLabel("idle", true, true, t) === "state.standby");
check("muted label", Model.stateLabel("idle", false, false, t) === "state.muted");
check("typed turn shows thinking even with mic off", Model.stateLabel("thinking", false, false, t) === "state.thinking");
check("acting label", Model.stateLabel("acting", true, false, t) === "state.acting");
check("paused label", Model.stateLabel("paused", true, false, t) === "state.paused");
check("unknown state reads idle", Model.stateLabel("whatever", true, false, t) === "state.idle");

check("penguin in all resting states", ["offline", "idle", "listening"].every(state => Model.glyph(state) === "󰌽"));
check("confirm keeps its own glyph", Model.glyph("confirm") === "󰋗");
check("listening is bright", Model.markOpacity("idle", false, true) === 1);
check("mic off is dim", Model.markOpacity("idle", false, false) < 1);
check("standby is dim", Model.markOpacity("idle", true, true) < 1);
check("offline is dim", Model.markOpacity("offline", false, true) < 1);
check("confirm is bright even with mic off", Model.markOpacity("confirm", false, false) === 1);

// The voice picker walks the list and wraps.
check("next voice", Model.nextVoice(["a", "b", "c"], "a") === "b");
check("next voice wraps", Model.nextVoice(["a", "b", "c"], "c") === "a");
check("unknown voice starts at the top", Model.nextVoice(["a", "b"], "zzz") === "a");
check("empty voices keep the current", Model.nextVoice([], "a") === "a");

// A watch line that is not a status object must not be mistaken for one.
check("parses a status line", Model.parseStatus('{"state":"idle"}').state === "idle");
check("rejects garbage", Model.parseStatus("not json") === null);
check("rejects an array", Model.parseStatus("[1,2]") === null);
check("rejects a bare string", Model.parseStatus('"hi"') === null);

if (failures > 0) {
  console.error(failures + " check(s) failed");
  process.exit(1);
}
console.log("all checks passed");
