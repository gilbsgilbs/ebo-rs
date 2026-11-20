//! OS-backed randomness.

/// Fill `buf` from the operating system CSPRNG.
pub fn fill(buf: &mut [u8]) {
    getrandom::fill(buf).expect("operating system randomness is unavailable");
}

/// Return `N` random bytes from the operating system CSPRNG.
pub fn bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    fill(&mut out);
    out
}
