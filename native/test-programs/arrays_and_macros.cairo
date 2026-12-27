// Arrays, and lines that only call macros.
fn total(values: Span<u32>) -> u32 {
    let mut sum: u32 = 0;
    let mut i: usize = 0;
    while i < values.len() {
        sum = sum + *values.at(i);
        i = i + 1;
    };
    sum
}

fn main() -> u32 {
    let arr = array![3_u32, 4_u32, 5_u32];
    let s = total(arr.span());
    assert!(s == 12, "sum is 12");
    s
}
