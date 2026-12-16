//! Host calls an arm64 guest makes with aggregates in them: Darwin's AAPCS64 on
//! the guest's side, x86-64 SysV on the host's, the shapes from a signature.
//! Scalars alone need none of this; the register map in `call_host` carries them.

use maclator_core::cpu::Cpu;

use crate::abi::ArgType as T;
use crate::abi::aggregate::{Aggregate, Eightbyte, HostClass, Shape, is_fp, width_of};

/// A SysV call: its registers and stack going in, its result registers coming out.
#[repr(C)]
#[derive(Default)]
struct Frame {
    function: u64,
    ints: [u64; 6],
    sse: [u64; 8],
    stack: u64,
    stack_words: u64,
    rax: u64,
    rdx: u64,
    xmm0: u64,
    xmm1: u64,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[unsafe(naked)]
unsafe extern "C" fn sysv_call(_frame: *mut Frame) {
    core::arch::naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "push rbx",
        "push r12",
        "mov rbx, rdi",
        "mov rcx, [rbx + 128]",
        "mov rsi, [rbx + 120]",
        // Three pushes from a call leave the stack aligned; an odd number of
        // stack words would not.
        "test rcx, 1",
        "jz 2f",
        "sub rsp, 8",
        "2:",
        "test rcx, rcx",
        "jz 3f",
        "dec rcx",
        "push qword ptr [rsi + rcx * 8]",
        "jmp 2b",
        "3:",
        "mov rdi, [rbx + 8]",
        "mov rsi, [rbx + 16]",
        "mov rdx, [rbx + 24]",
        "mov rcx, [rbx + 32]",
        "mov r8, [rbx + 40]",
        "mov r9, [rbx + 48]",
        "movq xmm0, [rbx + 56]",
        "movq xmm1, [rbx + 64]",
        "movq xmm2, [rbx + 72]",
        "movq xmm3, [rbx + 80]",
        "movq xmm4, [rbx + 88]",
        "movq xmm5, [rbx + 96]",
        "movq xmm6, [rbx + 104]",
        "movq xmm7, [rbx + 112]",
        "mov al, 8",
        "call [rbx]",
        "mov [rbx + 136], rax",
        "mov [rbx + 144], rdx",
        "movq [rbx + 152], xmm0",
        "movq [rbx + 160], xmm1",
        "lea rsp, [rbp - 16]",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}

/// An AAPCS64 homogeneous floating-point aggregate: its leaf type and count.
fn hfa(a: &Aggregate) -> Option<(T, usize)> {
    let first = a.leaves.first()?.ty;
    (is_fp(first) && a.leaves.len() <= 4 && a.leaves.iter().all(|l| l.ty == first))
        .then_some((first, a.leaves.len()))
}

/// Reads arguments where Darwin's AAPCS64 put them.
struct Guest<'a> {
    cpu: &'a Cpu,
    ngrn: usize,
    nsrn: usize,
    nsaa: u64,
}

impl Guest<'_> {
    fn stack(&mut self, size: usize, align: usize) -> Vec<u8> {
        self.nsaa = self.nsaa.next_multiple_of(align.max(1) as u64);
        let bytes = unsafe { std::slice::from_raw_parts(self.nsaa as *const u8, size) }.to_vec();
        self.nsaa += size as u64;
        bytes
    }

    fn int(&mut self, width: usize) -> Vec<u8> {
        if self.ngrn < 8 {
            self.ngrn += 1;
            return self.cpu.x[self.ngrn - 1].to_le_bytes()[..width].to_vec();
        }
        self.stack(width, width)
    }

    fn fp(&mut self, width: usize) -> Vec<u8> {
        if self.nsrn < 8 {
            self.nsrn += 1;
            return self.cpu.v[self.nsrn - 1][0].to_le_bytes()[..width].to_vec();
        }
        self.stack(width, width)
    }

    /// An argument's bytes, as they would sit in memory.
    fn take(&mut self, shape: &Shape) -> Vec<u8> {
        let a = match shape {
            Shape::Scalar(t) if is_fp(*t) => return self.fp(width_of(*t)),
            Shape::Scalar(t) => return self.int(width_of(*t)),
            Shape::Struct(a) => a,
        };
        let size = a.size.next_multiple_of(8);
        if let Some((leaf, count)) = hfa(a) {
            if self.nsrn + count <= 8 {
                let mut image = vec![0u8; size];
                for l in &a.leaves {
                    let bits = self.cpu.v[self.nsrn][0].to_le_bytes();
                    image[l.offset..l.offset + width_of(leaf)].copy_from_slice(&bits[..width_of(leaf)]);
                    self.nsrn += 1;
                }
                return image;
            }
            self.nsrn = 8;
            return self.stack(size, 8);
        }
        if a.size <= 16 {
            let words = size / 8;
            if self.ngrn + words <= 8 {
                let image = (0..words).flat_map(|i| self.cpu.x[self.ngrn + i].to_le_bytes()).collect();
                self.ngrn += words;
                return image;
            }
            self.ngrn = 8;
            return self.stack(size, 8);
        }
        // Larger ones travel as a pointer to a copy.
        let at = u64::from_le_bytes(self.int(8).try_into().unwrap());
        unsafe { std::slice::from_raw_parts(at as *const u8, a.size) }.to_vec()
    }
}

/// Places arguments where SysV wants them.
#[derive(Default)]
struct Host {
    ints: Vec<u64>,
    sse: Vec<u64>,
    stack: Vec<u64>,
}

fn words(image: &[u8]) -> impl Iterator<Item = u64> + '_ {
    image.chunks(8).map(|c| {
        let mut w = [0u8; 8];
        w[..c.len()].copy_from_slice(c);
        u64::from_le_bytes(w)
    })
}

impl Host {
    fn place(&mut self, shape: &Shape, image: &[u8]) -> Result<(), &'static str> {
        let a = match shape {
            Shape::Scalar(t) => {
                let value = words(image).next().unwrap_or(0);
                match is_fp(*t) {
                    true if self.sse.len() < 8 => self.sse.push(value),
                    false if self.ints.len() < 6 => self.ints.push(value),
                    _ => self.stack.push(value),
                }
                return Ok(());
            }
            Shape::Struct(a) => a,
        };
        match a.host_class()? {
            HostClass::Eightbytes { first, second } => {
                let classes: Vec<Eightbyte> = std::iter::once(first).chain(second).collect();
                let ints = classes.iter().filter(|&&c| c == Eightbyte::Integer).count();
                let sse = classes.len() - ints;
                if self.ints.len() + ints <= 6 && self.sse.len() + sse <= 8 {
                    for (class, word) in classes.iter().zip(words(image)) {
                        match class {
                            Eightbyte::Integer => self.ints.push(word),
                            Eightbyte::Sse => self.sse.push(word),
                        }
                    }
                    return Ok(());
                }
                self.stack.extend(words(image));
            }
            // SysV's MEMORY class: by value, on the stack.
            _ => self.stack.extend(words(image)),
        }
        Ok(())
    }
}

/// Call `host` with the arguments `shapes[1..]` describe, read from `cpu` the
/// way an arm64 caller passed them, and return `shapes[0]` the way it expects.
pub fn call(cpu: &mut Cpu, host: u64, shapes: &[Shape]) -> Result<(), &'static str> {
    let (ret, args) = shapes.split_first().ok_or("a signature with no return type")?;
    let mut guest = Guest { cpu, ngrn: 0, nsrn: 0, nsaa: cpu.x[31] };
    let mut placed = Host::default();
    let mut result = match ret {
        Shape::Struct(a) if matches!(a.host_class()?, HostClass::Indirect) => vec![0u8; a.size],
        _ => Vec::new(),
    };
    if !result.is_empty() {
        placed.ints.push(result.as_mut_ptr() as u64);
    }
    for shape in args {
        let image = guest.take(shape);
        placed.place(shape, &image)?;
    }
    let indirect = cpu.x[8];
    let mut frame = Frame { function: host, ..Frame::default() };
    frame.ints[..placed.ints.len()].copy_from_slice(&placed.ints);
    frame.sse[..placed.sse.len()].copy_from_slice(&placed.sse);
    frame.stack = placed.stack.as_ptr() as u64;
    frame.stack_words = placed.stack.len() as u64;
    unsafe { sysv_call(&mut frame) };

    match ret {
        Shape::Scalar(T::None) => {}
        Shape::Scalar(t) if is_fp(*t) => cpu.v[0] = [frame.xmm0, 0],
        Shape::Scalar(_) => cpu.x[0] = frame.rax,
        Shape::Struct(a) => {
            if result.is_empty() {
                let HostClass::Eightbytes { first, second } = a.host_class()? else {
                    return Err("a register-returned aggregate with no eightbytes");
                };
                let (mut ints, mut sse) = ([frame.rax, frame.rdx].into_iter(), [frame.xmm0, frame.xmm1].into_iter());
                result = std::iter::once(first)
                    .chain(second)
                    .flat_map(|class| match class {
                        Eightbyte::Integer => ints.next().unwrap_or(0),
                        Eightbyte::Sse => sse.next().unwrap_or(0),
                    }.to_le_bytes())
                    .collect();
                result.resize(a.size, 0);
            }
            if let Some((leaf, _)) = hfa(a) {
                for (i, l) in a.leaves.iter().enumerate() {
                    let mut bits = [0u8; 8];
                    bits[..width_of(leaf)].copy_from_slice(&result[l.offset..l.offset + width_of(leaf)]);
                    cpu.v[i] = [u64::from_le_bytes(bits), 0];
                }
            } else if a.size <= 16 {
                let mut w = words(&result);
                cpu.x[0] = w.next().unwrap_or(0);
                cpu.x[1] = w.next().unwrap_or(0);
            } else {
                unsafe { std::ptr::copy_nonoverlapping(result.as_ptr(), indirect as *mut u8, a.size) };
            }
        }
    }
    Ok(())
}

/// An arm64 call to make for a SysV caller: registers, the bytes its stack
/// arguments start with, and the indirect-result address.
pub struct GuestCall {
    pub x: [u64; 9],
    pub v: [u64; 8],
    pub stack: Vec<u8>,
    /// Copies of aggregates the guest receives by reference, alive for the call.
    _kept: Vec<Vec<u8>>,
}

/// What the arm64 callee left: x0, x1 and v0..v3.
pub struct GuestResult {
    pub x: [u64; 2],
    pub v: [u64; 4],
}

/// SysV's result registers.
#[derive(Default)]
pub struct HostResult {
    pub rax: u64,
    pub rdx: u64,
    pub xmm0: u64,
    pub xmm1: u64,
}

/// Reads arguments where a SysV caller put them.
struct HostArgs<'a> {
    ints: &'a [u64],
    sse: &'a [u64],
    stack: *const u64,
    ngrn: usize,
    nsrn: usize,
    words: usize,
}

impl HostArgs<'_> {
    fn stack_word(&mut self) -> u64 {
        self.words += 1;
        unsafe { self.stack.add(self.words - 1).read() }
    }

    fn int(&mut self) -> u64 {
        match self.ints.get(self.ngrn) {
            Some(&value) => {
                self.ngrn += 1;
                value
            }
            None => self.stack_word(),
        }
    }

    fn fp(&mut self) -> u64 {
        match self.sse.get(self.nsrn) {
            Some(&value) => {
                self.nsrn += 1;
                value
            }
            None => self.stack_word(),
        }
    }

    fn take(&mut self, shape: &Shape) -> Result<Vec<u8>, &'static str> {
        let a = match shape {
            Shape::Scalar(t) if is_fp(*t) => return Ok(self.fp().to_le_bytes().to_vec()),
            Shape::Scalar(_) => return Ok(self.int().to_le_bytes().to_vec()),
            Shape::Struct(a) => a,
        };
        let count = a.size.next_multiple_of(8) / 8;
        let mut image: Vec<u8> = match a.host_class()? {
            HostClass::Eightbytes { first, second } => {
                let classes: Vec<Eightbyte> = std::iter::once(first).chain(second).collect();
                let ints = classes.iter().filter(|&&c| c == Eightbyte::Integer).count();
                let fits = self.ngrn + ints <= self.ints.len()
                    && self.nsrn + (classes.len() - ints) <= self.sse.len();
                match fits {
                    true => classes
                        .iter()
                        .flat_map(|class| match class {
                            Eightbyte::Integer => self.int(),
                            Eightbyte::Sse => self.fp(),
                        }.to_le_bytes())
                        .collect(),
                    false => (0..count).flat_map(|_| self.stack_word().to_le_bytes()).collect(),
                }
            }
            _ => (0..count).flat_map(|_| self.stack_word().to_le_bytes()).collect(),
        };
        image.truncate(a.size);
        Ok(image)
    }
}

/// Lays arguments out the way Darwin's AAPCS64 wants them.
#[derive(Default)]
struct GuestArgs {
    x: [u64; 9],
    v: [u64; 8],
    ngrn: usize,
    nsrn: usize,
    stack: Vec<u8>,
    kept: Vec<Vec<u8>>,
}

impl GuestArgs {
    fn push_stack(&mut self, image: &[u8], size: usize, align: usize) {
        let at = self.stack.len().next_multiple_of(align.max(1));
        self.stack.resize(at, 0);
        let mut value = image.to_vec();
        value.resize(size, 0);
        self.stack.extend(value);
    }

    fn place(&mut self, shape: &Shape, image: &[u8]) {
        let word = |at: usize| words(&image[at.min(image.len())..]).next().unwrap_or(0);
        let a = match shape {
            Shape::Scalar(t) if is_fp(*t) && self.nsrn < 8 => {
                self.v[self.nsrn] = word(0);
                self.nsrn += 1;
                return;
            }
            Shape::Scalar(t) if !is_fp(*t) && self.ngrn < 8 => {
                self.x[self.ngrn] = word(0);
                self.ngrn += 1;
                return;
            }
            Shape::Scalar(t) => return self.push_stack(image, width_of(*t), width_of(*t)),
            Shape::Struct(a) => a,
        };
        let size = a.size.next_multiple_of(8);
        if let Some((leaf, count)) = hfa(a) {
            if self.nsrn + count <= 8 {
                for l in &a.leaves {
                    let mut bits = [0u8; 8];
                    bits[..width_of(leaf)].copy_from_slice(&image[l.offset..l.offset + width_of(leaf)]);
                    self.v[self.nsrn] = u64::from_le_bytes(bits);
                    self.nsrn += 1;
                }
                return;
            }
            self.nsrn = 8;
            return self.push_stack(image, size, 8);
        }
        if a.size <= 16 {
            let count = size / 8;
            if self.ngrn + count <= 8 {
                for w in words(image) {
                    self.x[self.ngrn] = w;
                    self.ngrn += 1;
                }
                return;
            }
            self.ngrn = 8;
            return self.push_stack(image, size, 8);
        }
        let copy = image.to_vec();
        let at = copy.as_ptr() as u64;
        self.kept.push(copy);
        self.place(&Shape::Scalar(T::Pointer), &at.to_le_bytes());
    }
}

/// A SysV call into arm64 code whose signature is `shapes`: the guest's
/// arguments, then, from what `run` returns, the SysV result.
pub fn from_host(
    shapes: &[Shape],
    ints: &[u64; 6],
    sse: &[u64; 8],
    stack: *const u64,
    run: impl FnOnce(&GuestCall) -> Result<GuestResult, String>,
) -> Result<HostResult, String> {
    let (ret, args) = shapes.split_first().ok_or("a signature with no return type")?;
    let indirect = matches!(ret, Shape::Struct(a) if matches!(a.host_class(), Ok(HostClass::Indirect)));
    let mut host = HostArgs { ints, sse, stack, ngrn: indirect as usize, nsrn: 0, words: 0 };
    let mut guest = GuestArgs::default();
    for shape in args {
        let image = host.take(shape)?;
        guest.place(shape, &image);
    }
    if indirect {
        guest.x[8] = ints[0];
    }
    let call = GuestCall { x: guest.x, v: guest.v, stack: guest.stack, _kept: guest.kept };
    let back = run(&call)?;
    let mut out = HostResult::default();
    match ret {
        Shape::Scalar(T::None) => {}
        Shape::Scalar(t) if is_fp(*t) => out.xmm0 = back.v[0],
        Shape::Scalar(_) => out.rax = back.x[0],
        Shape::Struct(_) if indirect => out.rax = ints[0],
        Shape::Struct(a) => {
            let mut image: Vec<u8> = match hfa(a) {
                Some((leaf, _)) => {
                    let mut image = vec![0u8; a.size];
                    for (i, l) in a.leaves.iter().enumerate() {
                        let bits = back.v[i].to_le_bytes();
                        image[l.offset..l.offset + width_of(leaf)].copy_from_slice(&bits[..width_of(leaf)]);
                    }
                    image
                }
                None => back.x.iter().flat_map(|w| w.to_le_bytes()).collect(),
            };
            image.resize(16, 0);
            let HostClass::Eightbytes { first, second } = a.host_class()? else {
                return Err("a register-returned aggregate with no eightbytes".into());
            };
            let (mut ints, mut sse) = (0, 0);
            for (class, word) in std::iter::once(first).chain(second).zip(words(&image)) {
                match class {
                    Eightbyte::Integer => {
                        *[&mut out.rax, &mut out.rdx][ints] = word;
                        ints += 1;
                    }
                    Eightbyte::Sse => {
                        *[&mut out.xmm0, &mut out.xmm1][sse] = word;
                        sse += 1;
                    }
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objc::encoding::signature;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Rect {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    }

    extern "C" fn grow(_this: u64, _sel: u64, r: Rect, by: f64) -> Rect {
        Rect { x: r.x - by, y: r.y - by, w: r.w + 2.0 * by, h: r.h + 2.0 * by }
    }

    extern "C" fn size_of_rect(_this: u64, _sel: u64, r: Rect) -> [f64; 2] {
        [r.w, r.h]
    }

    #[test]
    fn a_rect_crosses_in_four_vector_registers_and_comes_back_in_them() {
        let sig = signature("{CGRect={CGPoint=dd}{CGSize=dd}}48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16d48").unwrap();
        let mut cpu = Cpu::new();
        for (i, v) in [1.0f64, 2.0, 30.0, 40.0, 0.5].into_iter().enumerate() {
            cpu.v[i] = [v.to_bits(), 0];
        }
        call(&mut cpu, grow as *const () as u64, &sig.shapes).unwrap();
        let got: Vec<f64> = (0..4).map(|i| f64::from_bits(cpu.v[i][0])).collect();
        assert_eq!(got, [0.5, 1.5, 31.0, 41.0]);
    }

    #[test]
    fn a_sysv_rect_argument_reaches_the_guest_in_four_vector_registers() {
        let sig = signature("{CGSize=dd}48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16").unwrap();
        // SysV passes the 32-byte rect on the stack, by value.
        let stack = [1.0f64, 2.0, 3.0, 4.0].map(f64::to_bits);
        let ints = [7, 9, 0, 0, 0, 0];
        let out = from_host(&sig.shapes, &ints, &[0; 8], stack.as_ptr(), |call| {
            assert_eq!(&call.x[..2], &[7, 9]);
            assert_eq!(call.v[..4], stack);
            Ok(GuestResult { x: [0; 2], v: [call.v[2], call.v[3], 0, 0] })
        })
        .unwrap();
        assert_eq!([f64::from_bits(out.xmm0), f64::from_bits(out.xmm1)], [3.0, 4.0]);
    }

    #[test]
    fn a_two_double_aggregate_returns_in_two_vector_registers() {
        let sig = signature("{CGSize=dd}48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16").unwrap();
        let mut cpu = Cpu::new();
        for (i, v) in [1.0f64, 2.0, 3.0, 4.0].into_iter().enumerate() {
            cpu.v[i] = [v.to_bits(), 0];
        }
        call(&mut cpu, size_of_rect as *const () as u64, &sig.shapes).unwrap();
        assert_eq!([f64::from_bits(cpu.v[0][0]), f64::from_bits(cpu.v[1][0])], [3.0, 4.0]);
    }
}
