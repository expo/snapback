mod client;
mod data;
mod invariants;
mod search;
mod server;
mod store;
mod tiny;
mod world;

fn main() {
    tiny::reading(5);
    let run = search::explore(
        world::World::new(data::Defect::None, server::Restore::KeepDecisions),
        3,
    );
    println!(
        "Full model: depth {}, {} distinct states",
        run.depth, run.states
    );
    if let Some(failure) = run.failure {
        panic!("{failure}");
    }
}
