use super::{Fault, Journey, add, append, store::BOTH};

#[test]
fn print_accounting() {
    for kind in BOTH {
        let mut j = Journey::new("accounting", kind, Fault::None);
        j.seed();
        j.client().type_draft("a", "b").unwrap();
        j.tally.take();
        j.client().save("a").unwrap();
        let save = j.tally.take();
        assert_eq!(save.strict, 1);
        save.print(kind, "Save");

        j.body("ab", true);
        j.tally.take().print(kind, "pending window");

        let flight = j.request();
        j.tally.take().print(kind, "request");
        j.respond(flight);
        j.deliver(0).unwrap();
        j.tally.take().print(kind, "accepted install");
        j.drain();
    }
}

#[test]
fn print_replacement_accounting() {
    for kind in BOTH {
        for size in [3, 1_000] {
            let mut j = Journey::new("replacement", kind, Fault::None);
            for n in 0..size {
                j.server.other(add(&format!("n{n:04}"), "note")).unwrap();
            }
            j.tally.take();
            j.sync();
            j.tally
                .take()
                .print(kind, &format!("{size} rows initial fill"));
            j.server
                .other(super::Edit::Append {
                    id: "n0000".into(),
                    text: "b".into(),
                })
                .unwrap();
            j.tally.take();
            j.sync();
            j.tally
                .take()
                .print(kind, &format!("{size} rows one changed"));
            assert_eq!(j.client().window().unwrap().len(), size);
            j.tally
                .take()
                .print(kind, &format!("{size} rows full view"));
            j.drain();
        }
    }
}

#[test]
fn print_external_and_refused_accounting() {
    for kind in BOTH {
        let mut j = Journey::new("accounting-external", kind, Fault::None);
        j.seed();
        let flight = j.request();
        j.save("b");
        j.server.other(append("x")).unwrap();
        j.respond(flight);
        j.tally.take();
        j.deliver(0).unwrap();
        j.tally.take().print(kind, "external install while pending");
        j.drain();

        let mut j = Journey::new("accounting-refused", kind, Fault::None);
        j.seed();
        j.save("é");
        j.server.other(append(&"x".repeat(254))).unwrap();
        let request = j.request();
        j.respond(request);
        j.tally.take();
        j.deliver(0).unwrap();
        j.tally.take().print(kind, "refused install");
        j.drain();
    }
}
