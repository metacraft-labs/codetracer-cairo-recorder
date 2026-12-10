fn grow_bound() -> u32 {
    let mut n: u32 = 3;
    let mut c: u32 = 0;
    for i in 0..n {
        n = n + 1;
        c = c + i;
    };
    c
}

fn shadow_outer() -> u32 {
    let mut i: u32 = 100;
    let mut t: u32 = 0;
    for i in 0..2_u32 {
        t = t + i;
    };
    while i < 102 {
        i = i + 1;
    };
    i + t
}

fn discard() -> u32 {
    let mut k: u32 = 0;
    for _ in 1..=3_u8 {
        k = k + 2;
    };
    k
}

fn top_of_range() -> u64 {
    let mut k: u64 = 0;
    for j in 9223372036854775807..=9223372036854775807_u64 {
        k = k + j;
    };
    k
}

fn compute() -> felt252 {
    let a: u32 = grow_bound();
    let b: u32 = shadow_outer();
    let c: u32 = discard();
    let d: u64 = top_of_range();
    let total: felt252 = a.into() + b.into() + c.into() + (d - 9223372036854775800).into();
    total
}

fn main() -> felt252 {
    compute()
}
