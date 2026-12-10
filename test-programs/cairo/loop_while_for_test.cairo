fn loop_three() -> felt252 {
    let mut acc: felt252 = 0;
    let mut i: u32 = 0;
    while i < 3 {
        acc = acc + 1;
        i = i + 1;
    };
    acc
}

fn loop_double() -> felt252 {
    let mut acc: felt252 = 0;
    let mut i: u32 = 0;
    while i < 2 {
        acc = acc + 10;
        i = i + 1;
    };
    acc
}

fn loop_break() -> felt252 {
    let mut n: felt252 = 0;
    let mut i: u32 = 0;
    loop {
        if i == 4 { break n; };
        n = n + 5;
        i = i + 1;
    }
}

fn for_sum() -> u32 {
    let mut s: u32 = 0;
    for i in 0..5_u32 {
        s = s + i;
    };
    s
}

fn compute() -> felt252 {
    let a: felt252 = loop_three();
    let b: felt252 = loop_double();
    let c: felt252 = loop_break();
    let d: u32 = for_sum();
    let total: felt252 = a + b + c + d.into();
    total
}

fn main() -> felt252 {
    compute()
}
