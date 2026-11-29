use super::{
    INSTALLATION, Journey,
    store::{BOTH, Kind, Meter, Tally},
};
use crate::{Client, Status, client::Fault};
use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
};

const READY: &str = "save-boundary-ready";
const ID: &str = "a";

fn pause_at(edge: &str, wanted: &str) {
    if edge == wanted {
        println!("{READY}");
        io::stdout().flush().unwrap();
        let mut line = String::new();
        io::stdin().read_line(&mut line).unwrap();
        panic!("parent closed the control pipe without terminating the child");
    }
}

#[test]
#[ignore = "launched by the boundary test over a private stdin pipe"]
fn save_boundary_child() {
    let mut lines = io::stdin().lines();
    let location = PathBuf::from(lines.next().unwrap().unwrap());
    let kind = match lines.next().unwrap().unwrap().as_str() {
        "SQLite" => Kind::SQLite,
        "Native" => Kind::Native,
        other => panic!("unknown store: {other}"),
    };
    let mut meter = Meter::open(&location, kind, Tally::default());
    meter.boundary = Some(match lines.next().unwrap().unwrap().as_str() {
        "before" => |edge| pause_at(edge, "before"),
        "after" => |edge| pause_at(edge, "after"),
        other => panic!("unknown boundary: {other}"),
    });
    let mut client = Client::open(meter, INSTALLATION, 2).unwrap();
    client.save(ID).unwrap();
    panic!("Save returned without reaching the boundary");
}

#[test]
fn kill_on_either_side_of_strict_save() {
    for kind in BOTH {
        for edge in ["before", "after"] {
            let mut j = Journey::new("kill", kind, Fault::None);
            j.seed();
            j.client().type_draft(ID, "b").unwrap();
            drop(j.client.take());

            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::kill::save_boundary_child",
                    "--ignored",
                    "--nocapture",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let pid = child.id();
            fs::write(j.location.0.join("child.pid"), pid.to_string()).unwrap();
            println!("{kind:?} {edge}: started child PID {pid}");
            let mut input = child.stdin.take().unwrap();
            writeln!(input, "{}\n{kind:?}\n{edge}", j.location.store().display()).unwrap();
            input.flush().unwrap();
            // The child stays blocked in the target commit until this exact handle is killed.
            let ready = BufReader::new(child.stdout.take().unwrap())
                .lines()
                .map_while(Result::ok)
                .any(|line| line == READY);
            let stopped = child.kill();
            let status = child.wait().unwrap();
            assert!(ready, "child {pid} exited before reaching {edge}");
            stopped.unwrap();
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(status.signal(), Some(9));
            drop(input);

            j.reopen();
            if edge == "before" {
                j.body("a", false);
                assert_eq!(j.client().draft(ID).unwrap().unwrap().text, "b");
                let packet = j.request();
                assert!(packet.request().writes.is_empty());
                j.respond(packet);
            } else {
                j.body("ab", true);
                assert_eq!(j.client().draft(ID).unwrap(), None);
                let packet = j.request();
                let [item] = &packet.request().writes[..] else {
                    panic!("one durable append")
                };
                let handle = j.client().handle(item.id);
                j.status(handle, Status::Saved);
                j.respond(packet);
            }
            j.drain();
        }
    }
}
