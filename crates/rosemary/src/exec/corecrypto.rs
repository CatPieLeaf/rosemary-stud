//! The corecrypto a translated guest's system libraries import: no
//! libcorecrypto ships in the arm64 base. Structures the guest calls through
//! hold stubs, which `stub` turns host functions into.

use std::sync::OnceLock;

use machish::resolve::SyntheticDylib;
use sha2::block_api::compress256;

pub fn provider(stub: impl Fn(u64) -> u64) -> SyntheticDylib {
    RNG.get_or_init(|| [stub(generate as *const () as u64)]);
    SHA256.get_or_init(|| Sha256Info {
        output_size: 32,
        state_size: STATE as u64,
        block_size: BLOCK as u64,
        oid_size: 0,
        oid: 0,
        initial_state: IV.as_ptr() as u64,
        compress: stub(compress as *const () as u64),
        final_: stub(finish as *const () as u64),
        implementation: 0,
    });
    let mut lib = SyntheticDylib::new("<translated corecrypto>");
    lib.flat(true)
        .define_fn("_ccrng", ccrng as *const ())
        .define_fn("_ccrng_uniform", ccrng_uniform as *const ())
        .define_fn("_ccsha256_di", ccsha256_di as *const ())
        .define_fn("_ccdigest_init", ccdigest_init as *const ())
        .define_fn("_ccdigest_update", ccdigest_update as *const ())
        .define_fn("_cc_clear", cc_clear as *const ());
    lib
}

/// `struct ccrng_state`: one function pointer, which the guest calls itself.
static RNG: OnceLock<[u64; 1]> = OnceLock::new();

/// `struct ccrng_state *ccrng(int *error)`: the system generator.
extern "C" fn ccrng(error: *mut i32) -> u64 {
    if !error.is_null() {
        unsafe { error.write(0) };
    }
    RNG.get().map_or(0, |state| state.as_ptr() as u64)
}

/// The generator's `int generate(struct ccrng_state *, size_t, void *)`.
extern "C" fn generate(_rng: u64, len: usize, out: *mut u8) -> i32 {
    let mut done = 0;
    while done < len {
        match unsafe { libc::getrandom(out.add(done).cast(), len - done, 0) } {
            n if n > 0 => done += n as usize,
            _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            _ => return -1,
        }
    }
    0
}

/// `int ccrng_uniform(struct ccrng_state *, uint64_t bound, uint64_t *rand)`:
/// a value below `bound`, drawn without modulo bias.
extern "C" fn ccrng_uniform(rng: u64, bound: u64, rand: *mut u64) -> i32 {
    if bound == 0 {
        return -1;
    }
    // Values from `limit` up would make the low ones likelier; draw again.
    let limit = u64::MAX - u64::MAX % bound;
    loop {
        let mut value = 0u64;
        if generate(rng, 8, (&raw mut value).cast()) != 0 {
            return -1;
        }
        if value < limit {
            unsafe { rand.write(value % bound) };
            return 0;
        }
    }
}

const STATE: usize = 32;
const BLOCK: usize = 64;

const IV: [u32; 8] = [
    0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab,
    0x5be0_cd19,
];

/// `struct ccdigest_info`.
#[repr(C)]
struct Sha256Info {
    output_size: u64,
    state_size: u64,
    block_size: u64,
    oid_size: u64,
    oid: u64,
    initial_state: u64,
    compress: u64,
    final_: u64,
    implementation: u64,
}

static SHA256: OnceLock<Sha256Info> = OnceLock::new();

/// `const struct ccdigest_info *ccsha256_di(void)`.
extern "C" fn ccsha256_di() -> u64 {
    SHA256.get().map_or(0, |info| info as *const Sha256Info as u64)
}

/// corecrypto's context: the bit count, the state, a partial block, and how
/// much of the block is filled.
#[repr(C)]
struct Context {
    nbits: u64,
    state: [u32; 8],
    data: [u8; BLOCK],
    num: u32,
}

/// `void ccdigest_init(const struct ccdigest_info *, ccdigest_ctx_t)`.
extern "C" fn ccdigest_init(_di: u64, ctx: *mut Context) {
    let ctx = unsafe { &mut *ctx };
    ctx.nbits = 0;
    ctx.state = IV;
    ctx.num = 0;
}

/// `void ccdigest_update(const struct ccdigest_info *, ccdigest_ctx_t,
/// size_t, const void *)`.
extern "C" fn ccdigest_update(_di: u64, ctx: *mut Context, len: usize, data: *const u8) {
    let ctx = unsafe { &mut *ctx };
    let mut data = unsafe { std::slice::from_raw_parts(data, len) };
    while !data.is_empty() {
        let at = ctx.num as usize;
        let take = data.len().min(BLOCK - at);
        ctx.data[at..at + take].copy_from_slice(&data[..take]);
        ctx.num += take as u32;
        data = &data[take..];
        if ctx.num as usize == BLOCK {
            compress256(&mut ctx.state, &[ctx.data]);
            ctx.nbits += (BLOCK * 8) as u64;
            ctx.num = 0;
        }
    }
}

/// The info's `void compress(ccdigest_state_t, size_t nblocks, const void *)`.
extern "C" fn compress(state: *mut [u32; 8], blocks: usize, data: *const [u8; BLOCK]) {
    compress256(unsafe { &mut *state }, unsafe { std::slice::from_raw_parts(data, blocks) });
}

/// The info's `void final(const struct ccdigest_info *, ccdigest_ctx_t,
/// unsigned char *digest)`.
extern "C" fn finish(_di: u64, ctx: *mut Context, digest: *mut u8) {
    let ctx = unsafe { &mut *ctx };
    let bits = ctx.nbits + u64::from(ctx.num) * 8;
    let mut at = ctx.num as usize;
    ctx.data[at] = 0x80;
    at += 1;
    if at > BLOCK - 8 {
        ctx.data[at..].fill(0);
        compress256(&mut ctx.state, &[ctx.data]);
        at = 0;
    }
    ctx.data[at..BLOCK - 8].fill(0);
    ctx.data[BLOCK - 8..].copy_from_slice(&bits.to_be_bytes());
    compress256(&mut ctx.state, &[ctx.data]);
    for (i, word) in ctx.state.iter().enumerate() {
        unsafe { std::ptr::copy_nonoverlapping(word.to_be_bytes().as_ptr(), digest.add(i * 4), 4) };
    }
}

/// `void cc_clear(size_t, void *)`, which must not be optimized away.
extern "C" fn cc_clear(len: usize, dst: *mut u8) {
    for i in 0..len {
        unsafe { dst.add(i).write_volatile(0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256(message: &[u8]) -> [u8; 32] {
        let mut ctx = Context { nbits: 0, state: [0; 8], data: [0; BLOCK], num: 0 };
        let mut out = [0u8; 32];
        ccdigest_init(0, &mut ctx);
        // In uneven pieces, so the partial block carries over.
        for piece in message.chunks(7) {
            ccdigest_update(0, &mut ctx, piece.len(), piece.as_ptr());
        }
        finish(0, &mut ctx, out.as_mut_ptr());
        out
    }

    #[test]
    fn digests_match_sha2() {
        use sha2::Digest;
        for len in [0, 3, 55, 56, 63, 64, 65, 200] {
            let message: Vec<u8> = (0..len).map(|i| i as u8).collect();
            assert_eq!(sha256(&message)[..], sha2::Sha256::digest(&message)[..], "{len} bytes");
        }
    }

    #[test]
    fn uniform_stays_below_its_bound() {
        for _ in 0..100 {
            let mut value = u64::MAX;
            assert_eq!(ccrng_uniform(0, 7, &mut value), 0);
            assert!(value < 7);
        }
    }
}
