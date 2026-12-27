// Loop-heavy workload for the tracing benchmark: 20 calls of an iterative
// Fibonacci, each a loop of 100 iterations.
fn fib(n: u32) -> felt252 {
    let mut a: felt252 = 0;
    let mut b: felt252 = 1;
    let mut i: u32 = 0;
    while i < n {
        let next = a + b;
        a = b;
        b = next;
        i = i + 1;
    };
    a
}

fn main() -> felt252 {
    let mut total: felt252 = 0;
    let mut k: u32 = 0;
    while k < 20 {
        total = total + fib(100);
        k = k + 1;
    };
    total
}
