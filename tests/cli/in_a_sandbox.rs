//! What works in the sandboxes of coding agents, where a command may signal, and
//! perhaps look at, only the processes that run in the same one.

use crate::sandbox::*;

const CONFIG: &str = "
    tasks.hold = { weight = 4, cmd = ['sh', '-c', '''
        trap \"echo TERM >> signals; exit 3\" TERM; . hold
    '''] }
    tasks.leaves = { weight = 1, cmd = ['sh', '-c', 'hold leaves &'] }
";

const NO_SIGNALS: &str = "(deny signal)";
const NO_LOOKS: &str = "(deny process-info*) (deny sysctl-read (sysctl-name-prefix \"kern.proc\"))";

fn start(sandbox: &Sandbox, denied: &str, args: &str) -> Process {
    let mut command = sandbox.command("sandbox-exec");
    let rules = format!(
        "(version 1) (allow default) {denied}
         (allow signal process-info* (target same-sandbox))"
    );
    command.args(["-p", &rules, "loadmaster"]);
    command.args(args.split(' '));
    Process::start(command)
}

#[test]
fn what_it_may_not_look_at_keeps_its_slot_or_its_place() {
    let sandbox = Sandbox::new(4, CONFIG);
    // Only what the task left behind holds the slot, and only a `loadmaster` the place.
    sandbox.hold("leaves").exits(0);
    let mut hold = sandbox.wait_in_line("hold");
    let clean = start(&sandbox, NO_LOOKS, "clean").exits(0).stdout;
    assert_eq!(clean, "nothing to reclaim\n");
    start(&sandbox, NO_LOOKS, "run hold --max-wait 0").exits(75);
    sandbox.release("leaves");
    sandbox.release("hold");
    hold.exits(0);
}

#[test]
fn a_cancel_leaves_the_signal_to_the_jobs_loadmaster() {
    let sandbox = Sandbox::new(4, CONFIG);
    let mut hold = sandbox.hold("hold");
    start(&sandbox, NO_SIGNALS, "cancel 1").exits(0);
    hold.exits(3);
    assert_eq!(sandbox.read("signals"), "TERM\n");
}

#[test]
fn a_cancel_says_why_it_cannot_continue_a_loadmaster_that_is_stopped() {
    let sandbox = Sandbox::new(4, CONFIG);
    let mut hold = sandbox.hold("hold");
    hold.signal(libc::SIGSTOP);
    let said = start(&sandbox, NO_SIGNALS, "cancel 1").exits(125).stderr;
    let why = "cannot stop job #1: its loadmaster ";
    assert!(said.contains(why), "{said}");
    sandbox.run("cancel 1");
    hold.exits(3);
    assert_eq!(sandbox.read("signals"), "TERM\n");
}

#[test]
fn a_cancel_does_itself_what_a_loadmaster_that_died_did_not() {
    let sandbox = Sandbox::new(4, CONFIG);
    let mut hold = sandbox.hold("hold");
    // Asked, it does nothing, and the cancel cannot see why.
    hold.signal(libc::SIGSTOP);
    let mut cancel = start(&sandbox, NO_LOOKS, "cancel 1");
    until(|| !sandbox.history().is_empty());
    hold.signal(libc::SIGKILL);
    hold.exits(-libc::SIGKILL);
    cancel.exits(0);
    assert_eq!(sandbox.read("signals"), "TERM\n");
}
