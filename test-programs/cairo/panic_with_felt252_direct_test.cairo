// Companion to panic_with_felt252_test.cairo: that program panics through
// a failing `assert!`; this one calls `panic_with_felt252` unconditionally.
// A program stops at its first panic, so each path needs its own program.
//
// `a` is bound before the panic and must keep its source value (41) in
// the trace; the panic payload is the short string 'OVERFLOW', which the
// recorder decodes into the panic event's text.

fn overflow() -> felt252 {
    panic_with_felt252('OVERFLOW')
}

fn compute() -> felt252 {
    let a: felt252 = 41;
    let b: felt252 = overflow();
    a + b
}

fn main() -> felt252 {
    compute()
}
