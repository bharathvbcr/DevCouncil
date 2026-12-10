mod util;

struct Worker;

impl Worker {
    fn run(&self, x: i32) -> i32 {
        self.step(x)
    }

    fn step(&self, x: i32) -> i32 {
        x + 1
    }
}

fn dead_internal() -> i32 {
    0
}

fn main() {
    let w: Worker = Worker;
    let v = w.run(10);
    let _ = util::compute(v);
}
