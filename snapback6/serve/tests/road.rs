#![cfg(unix)]
#![forbid(unsafe_code)]

use std::{
    fs,
    io::{self, BufRead, BufReader, Read as _, Write as _},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use exact_collection_api::{
    Collection, Cut, Descriptor, Field, Holding, Projection, Row, Scalar, Source, Value,
};
use exact_collection_door::{
    CollectionOp, CollectionReply, CollectionWork, Edit, EditDelivery, EditReply, OperationId,
    Write, collection_id,
};
use exact_store_file_host::NativeDirectory;
use exact_sync_api::{Availability, Dismissed, Installed, Limits, Stopped};
use exact_sync_device::{Binding, Error, Table};
use exact_sync_door::{AppCollection, Door, Stepped};
use exact_sync_transport::{Exchange, Http};
use exact_sync_writer::Partition;

const INCARNATION: u64 = 1;
const APP: AppCollection<'static> = AppCollection {
    app_id: "dev.exact.notes",
    name: "notes",
    shape: 7,
    version: 9,
};
const LIMITS: Limits = Limits {
    run: 64,
    kept: 192,
    rows: 256,
    gone: 256,
    pending: 64,
};
const IO_LIMIT: Duration = Duration::from_secs(3);

fn root() -> tempfile::TempDir {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/road");
    fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base.canonicalize().unwrap()).unwrap()
}

fn command(data: &Path, incarnation: u64) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_snapback6-serve"));
    command
        .arg("--data")
        .arg(data)
        .args(["--listen", "127.0.0.1:0", "--incarnation"])
        .arg(incarnation.to_string());
    command
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        // Child retains the PID of this test's own server.
        if self
            .0
            .try_wait()
            .expect("check the development carriage")
            .is_none()
        {
            let _ = self.0.kill();
            self.0.wait().expect("reap the development carriage");
        }
    }
}

struct Server {
    _process: Process,
    address: SocketAddr,
}

impl Server {
    fn start(data: &Path) -> Self {
        Self::spawn(command(data, INCARNATION))
    }

    fn spawn(mut command: Command) -> Self {
        let mut process = Process(command.stdout(Stdio::piped()).spawn().unwrap());
        let mut stdout = BufReader::new(process.0.stdout.take().unwrap());
        let mut line = String::new();
        stdout
            .read_line(&mut line)
            .expect("read server readiness line");
        let address = line
            .trim()
            .parse()
            .expect("server prints its bound address");
        Self {
            _process: process,
            address,
        }
    }

    fn register(&self, installation: u8) {
        assert_eq!(
            status(
                self.address,
                "POST",
                "/v1/register",
                16,
                &[installation; 16]
            ),
            "HTTP/1.1 204 No Content"
        );
    }

    fn link(&self) -> Http {
        Http::new(
            self.address,
            "/v1/request",
            IO_LIMIT,
            IO_LIMIT,
            IO_LIMIT,
            1 << 20,
        )
    }
}

fn status(address: SocketAddr, method: &str, path: &str, length: usize, body: &[u8]) -> String {
    let mut stream = TcpStream::connect_timeout(&address, IO_LIMIT).unwrap();
    stream.set_write_timeout(Some(IO_LIMIT)).unwrap();
    stream.set_read_timeout(Some(IO_LIMIT)).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/octet-stream\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    stream.write_all(body).unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    line.trim_end().to_owned()
}

const fn field(number: u32, scalar: Scalar) -> Field {
    Field {
        number,
        scalar,
        nullable: false,
        apart: None,
    }
}

const NOTE_FIELDS: &[Field] = &[
    field(1, Scalar::Text),
    field(2, Scalar::Text),
    field(3, Scalar::Text),
];
const DRAFT_FIELDS: &[Field] = &[field(1, Scalar::Bytes), field(2, Scalar::Bytes)];

fn catalog(notes: u32) -> [Collection<'static>; 2] {
    [
        Collection {
            id: notes,
            holding: Holding::Resident,
            shape: 1,
            version: 1,
            fields: NOTE_FIELDS,
            primary: &[1],
            order: &[Projection {
                field: 1,
                descending: false,
            }],
            prefix_len: 0,
        },
        Collection {
            id: 2,
            holding: Holding::Resident,
            shape: 2,
            version: 1,
            fields: DRAFT_FIELDS,
            primary: &[1],
            order: &[],
            prefix_len: 0,
        },
    ]
}

fn table(collection: &Collection<'_>) -> Table {
    Table {
        collection: collection.id,
        shape: collection.shape,
        version: collection.version,
    }
}

fn row(key: &str, title: &str) -> Row {
    Row {
        shape: APP.shape,
        version: APP.version,
        fields: vec![Value::Text(key.into()), Value::Text(title.into())],
    }
}

struct Device<'a> {
    door: Door<'a, NativeDirectory, u64>,
    capability: u64,
    send_due: bool,
}

impl<'a> Device<'a> {
    fn open(root: &Path, installation: u8, incarnation: u64, catalog: &'a Descriptor<'a>) -> Self {
        let path = root.join(format!("device-{installation}"));
        let door = Door::launch(
            NativeDirectory::new(7, Default::default()),
            &path,
            Partition {
                catalog,
                binding: Binding {
                    source: catalog.sources[0].id,
                    notes: table(&catalog.collections[0]),
                    drafts: table(&catalog.collections[1]),
                },
                incarnation,
                installation: [installation; 16],
                limits: LIMITS,
            },
            APP,
        )
        .unwrap();
        let mut device = Self {
            door,
            capability: 0,
            send_due: false,
        };
        assert!(matches!(
            device.call(CollectionOp::Open {
                app_id: APP.app_id.into(),
                name: APP.name.into(),
            }),
            CollectionReply::Opened(Ok(_))
        ));
        device
    }

    fn call(&mut self, op: CollectionOp) -> CollectionReply {
        self.capability += 1;
        self.door
            .post(CollectionWork {
                capability: self.capability,
                op,
            })
            .unwrap();
        match self.step().unwrap() {
            Stepped::Collection { capability, reply } => {
                assert_eq!(capability, self.capability);
                reply
            }
            other => panic!("expected collection answer, got {other:?}"),
        }
    }

    fn step(&mut self) -> Option<Stepped<u64>> {
        loop {
            let answer = self.door.step();
            if answer.is_some() || !self.door.active() {
                return answer;
            }
        }
    }

    fn edit(&mut self, write: Write) {
        let expected_head = self.door.head();
        let op = OperationId {
            epoch: self.door.epoch(),
            counter: expected_head.seq + 1,
        };
        let reply = self.call(CollectionOp::Edit(Edit {
            collection: collection_id(APP.app_id, APP.name).unwrap(),
            op,
            expected_head,
            writes: vec![write],
        }));
        assert!(
            matches!(reply, CollectionReply::Edited(EditDelivery::Answer(EditReply::Committed { op: committed, .. })) if committed == op),
            "{reply:?}"
        );
        self.send_due = true;
    }

    fn rows(&mut self) -> Vec<Row> {
        let CollectionReply::Read(Ok(window)) = self.call(CollectionOp::Read {
            from: Cut::Low,
            limit: usize::from(LIMITS.rows),
        }) else {
            panic!("expected a readable local window");
        };
        assert_eq!(window.head, self.door.head());
        window.rows.into_iter().map(|entry| entry.row).collect()
    }

    fn round(
        &mut self,
        link: &mut impl Exchange<Error = io::Error>,
        timer: bool,
    ) -> io::Result<Option<Installed<Error>>> {
        self.send_due |= timer;
        if timer
            && !self.door.retired()
            && !self.door.active()
            && (self.door.held().is_some()
                || matches!(self.door.availability(), Availability::Failed(_)))
        {
            assert!(self.door.recover().is_none());
        }
        assert!(self.step().is_none());
        if !self.send_due || self.door.held().is_some() {
            return Ok(None);
        }
        let Some(request) = self.door.request() else {
            return Ok(None);
        };
        self.send_due = false;
        // This synchronous host holds only one in-flight exchange. The next
        // timer may ask the door for fresh request bytes after a lost reply.
        let reply = link.exchange(&request)?;
        self.door.install(reply);
        match self.step().unwrap() {
            Stepped::Installed(answer) => Ok(Some(answer)),
            other => panic!("expected install answer, got {other:?}"),
        }
    }

    fn sync(&mut self, server: &Server, timer: bool) -> Installed<Error> {
        self.round(&mut server.link(), timer)
            .unwrap()
            .expect("a request was due")
    }
}

fn with_catalog(test: impl FnOnce(&Descriptor<'_>)) {
    let notes = collection_id(APP.app_id, APP.name).unwrap();
    let collections = catalog(notes);
    let sources = [Source {
        id: 3,
        collections: &[notes],
    }];
    test(&Descriptor {
        sources: &sources,
        collections: &collections,
    })
}

fn with_devices(test: impl for<'a> FnOnce(&Path, Server, Device<'a>, Device<'a>)) {
    with_catalog(|catalog| {
        let root = root();
        let data = root.path().join("server");
        fs::create_dir(&data).unwrap();
        let server = Server::start(&data);
        server.register(1);
        server.register(2);
        let a = Device::open(root.path(), 1, INCARNATION, catalog);
        let b = Device::open(root.path(), 2, INCARNATION, catalog);
        test(&data, server, a, b);
    });
}

fn timed(name: &str, test: impl FnOnce()) {
    let started = Instant::now();
    test();
    println!(
        "road {name}: {:.3} ms",
        started.elapsed().as_secs_f64() * 1000.0
    );
}

#[test]
fn a_row_added_on_one_device_is_listed_on_the_other() {
    timed("row crosses to the other device", || {
        with_devices(|_, server, mut a, mut b| {
            a.edit(Write::Add(row("a1", "First from A")));
            assert_eq!(a.rows(), [row("a1", "First from A")]);
            assert!(b.rows().is_empty());
            assert_eq!(a.sync(&server, false), Installed::Installed);
            assert_eq!(b.sync(&server, true), Installed::Installed);
            assert_eq!(a.rows(), [row("a1", "First from A")]);
            assert_eq!(b.rows(), [row("a1", "First from A")]);
            assert_eq!(a.door.writes(), Some(vec![]));
            assert_eq!(b.door.writes(), Some(vec![]));
        });
    });
}

#[test]
fn a_refused_title_edit_is_kept_and_dismissed() {
    timed("refused title edit is kept and dismissed", || {
        with_devices(|_, server, mut a, mut b| {
            a.edit(Write::Add(row("delete-me", "Original")));
            a.edit(Write::Add(row("keep-me", "Survives")));
            assert_eq!(a.sync(&server, false), Installed::Installed);
            assert_eq!(b.sync(&server, true), Installed::Installed);
            assert_eq!(
                b.rows(),
                [row("delete-me", "Original"), row("keep-me", "Survives")]
            );

            b.edit(Write::Remove(vec![Value::Text("delete-me".into())]));
            assert_eq!(b.sync(&server, false), Installed::Installed);

            a.edit(Write::Put(row("delete-me", "Edited offline")));
            assert_eq!(
                a.rows(),
                [
                    row("delete-me", "Edited offline"),
                    row("keep-me", "Survives")
                ]
            );
            let [pending] = a.door.writes().unwrap().try_into().unwrap();
            assert_eq!(pending.refused, None);
            assert_eq!(a.sync(&server, false), Installed::Installed);
            let [kept] = a.door.writes().unwrap().try_into().unwrap();
            assert_eq!(kept.handle, pending.handle);
            assert_eq!(kept.operation, pending.operation);
            assert_eq!(kept.refused, Some(2)); // Missing row.
            assert_eq!(a.door.waiting(), Some(0));

            let head = a.door.head();
            a.door.dismiss(kept.handle);
            assert!(matches!(
                a.step(),
                Some(Stepped::Dismissed(Dismissed::Dismissed))
            ));
            assert_eq!(a.door.head(), head);
            assert_eq!(a.door.writes(), Some(vec![]));
            assert_eq!(a.rows(), [row("keep-me", "Survives")]);
            assert_eq!(b.rows(), a.rows());
        });
    });
}

#[test]
fn both_devices_continue_after_server_restart() {
    timed("both devices continue after server restart", || {
        with_devices(|data, server, mut a, mut b| {
            b.edit(Write::Add(row("b", "Written by B")));
            assert_eq!(b.sync(&server, false), Installed::Installed);
            assert_eq!(a.sync(&server, true), Installed::Installed);
            a.edit(Write::Add(row("a", "Written by A before restart")));
            assert_eq!(a.sync(&server, false), Installed::Installed);
            let saved = [
                row("a", "Written by A before restart"),
                row("b", "Written by B"),
            ];
            assert_eq!(a.rows(), saved);
            assert_eq!(b.rows(), [row("b", "Written by B")]);

            drop(server);
            let server = Server::start(data);
            assert_eq!(b.sync(&server, true), Installed::Installed);
            assert!(matches!(
                a.sync(&server, true),
                Installed::Installed | Installed::NothingNew
            ));
            assert_eq!(a.rows(), saved);
            assert_eq!(b.rows(), saved);
            assert_eq!(a.door.writes(), Some(vec![]));
            assert_eq!(b.door.writes(), Some(vec![]));
        });
    });
}

struct DropFirstReply {
    http: Http,
    lost: Option<(Vec<u8>, Vec<u8>)>,
}

impl Exchange for DropFirstReply {
    type Error = io::Error;

    fn exchange(&mut self, request: &[u8]) -> io::Result<Vec<u8>> {
        let reply = self.http.exchange(request)?;
        if let Some((sent, received)) = &self.lost {
            assert_eq!(request, sent);
            assert_eq!(&reply, received);
            Ok(reply)
        } else {
            self.lost = Some((request.to_vec(), reply));
            Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "discarded one complete reply",
            ))
        }
    }
}

#[test]
fn a_dropped_reply_converges_without_a_duplicate() {
    timed("dropped reply converges without a duplicate", || {
        with_devices(|_, server, mut a, mut b| {
            let mut link = DropFirstReply {
                http: server.link(),
                lost: None,
            };

            a.edit(Write::Add(row("once", "One committed row")));
            assert_eq!(
                a.round(&mut link, false).unwrap_err().kind(),
                io::ErrorKind::ConnectionAborted
            );
            assert_eq!(a.door.waiting(), Some(1));
            assert_eq!(a.round(&mut link, false).unwrap(), None);
            assert_eq!(a.rows(), [row("once", "One committed row")]);
            assert!(b.rows().is_empty());
            assert_eq!(b.sync(&server, true), Installed::Installed);
            assert_eq!(b.rows(), [row("once", "One committed row")]);

            assert_eq!(
                a.round(&mut link, true).unwrap(),
                Some(Installed::Installed)
            );
            assert_eq!(a.door.waiting(), Some(0));
            assert_eq!(a.door.writes(), Some(vec![]));
            assert_eq!(a.rows(), [row("once", "One committed row")]);
            assert_eq!(b.rows(), a.rows());
        });
    });
}

fn assert_startup_refused(mut command: Command, difference: &str) {
    let mut process = Process(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stdout = BufReader::new(process.0.stdout.take().unwrap());
    let mut line = String::new();
    assert_eq!(
        stdout.read_line(&mut line).unwrap(),
        0,
        "unexpected address {line:?}"
    );
    assert!(!process.0.wait().unwrap().success());
    let mut stderr = String::new();
    process
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(stderr.contains(difference), "{stderr}");
}

#[test]
fn wrong_incarnation_refuses_startup_and_stops_the_door() {
    timed(
        "wrong incarnation refuses startup and stops the door",
        || {
            with_catalog(|catalog| {
                let root = root();
                let data = root.path().join("server");
                fs::create_dir(&data).unwrap();
                let server = Server::start(&data);
                server.register(1);
                server.register(2);
                drop(server);

                assert_startup_refused(
                    command(&data, 2),
                    "ledger incarnation differs: stored 1, supplied 2",
                );
                for (flag, stored, supplied) in [
                    ("run", 64, 63),
                    ("kept", 192, 191),
                    ("rows", 256, 255),
                    ("gone", 256, 255),
                ] {
                    let mut different = command(&data, INCARNATION);
                    different.arg(format!("--{flag}")).arg(supplied.to_string());
                    assert_startup_refused(
                        different,
                        &format!("ledger {flag} differs: stored {stored}, supplied {supplied}"),
                    );
                }

                let server = Server::start(&data);
                let mut a = Device::open(root.path(), 1, 2, catalog);
                let mut b = Device::open(root.path(), 2, INCARNATION, catalog);
                a.edit(Write::Add(row("private", "Readable after wrong peer")));
                assert_eq!(a.rows(), [row("private", "Readable after wrong peer")]);
                // The wire refusal carries reason 2; the door records its own stop reason.
                assert_eq!(a.sync(&server, false), Installed::RefusedByServer(2));
                assert_eq!(a.door.stopped(), Stopped::WrongPeer);
                assert_eq!(a.round(&mut server.link(), true).unwrap(), None);
                assert_eq!(a.rows(), [row("private", "Readable after wrong peer")]);

                b.edit(Write::Add(row("shared", "Right incarnation")));
                assert_eq!(b.sync(&server, false), Installed::Installed);
                assert_eq!(b.rows(), [row("shared", "Right incarnation")]);
            });
        },
    );
}

#[test]
fn development_routes_bound_requests_before_the_body() {
    timed("development routes bound requests before the body", || {
        let root = root();
        let mut small = command(root.path(), INCARNATION);
        small.args(["--run", "2"]);
        let server = Server::spawn(small);
        let address = server.address;
        // 83 header bytes, then two length-prefixed operations of 4229 bytes.
        let longest = 8545;
        for (method, path, length, body, expected) in [
            (
                "GET",
                "/v1/request",
                0,
                b"".as_slice(),
                "405 Method Not Allowed",
            ),
            ("POST", "/other", 0, b"", "404 Not Found"),
            ("POST", "/v1/register", 15, b"", "400 Bad Request"),
            ("POST", "/v1/register", 17, b"", "413 Content Too Large"),
            (
                "POST",
                "/v1/request",
                longest + 1,
                b"",
                "413 Content Too Large",
            ),
        ] {
            assert_eq!(
                status(address, method, path, length, body),
                format!("HTTP/1.1 {expected}")
            );
        }
        assert_eq!(
            status(address, "POST", "/v1/request", longest, &vec![0; longest]),
            "HTTP/1.1 200 OK"
        );
    });
}
