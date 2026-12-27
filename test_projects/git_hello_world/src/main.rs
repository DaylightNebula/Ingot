/// Prints a number with each git dependency, `itoa` is pinned to a commit and `ryu` follows a branch.
fn main() {
    let mut integer = itoa::Buffer::new();
    let mut float = ryu::Buffer::new();
    println!("Hello world from itoa {} and ryu {}!", integer.format(42), float.format(1.5));
}
