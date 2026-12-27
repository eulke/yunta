//! The calls to the kernel that a box of Linux is refused, as the seccomp filter that `bwrap`
//! installs before the command starts.
//!
//! A box has a network of its own, and two doors of the kernel go around it. A socket of the family
//! `AF_VSOCK` reaches the host of a virtual machine, and what listens for one on the machine
//! itself. And `io_uring` makes sockets with no call that a filter sees. So a box makes sockets of
//! the four families that programs use on any machine, and has no `io_uring`. Both answer what a
//! kernel without them says, and the programs that know them have another way.
//!
//! A filter sees the numbers of a call and never what a pointer leads to. It cannot tell the Unix
//! socket of another program from one of the box, so [`super::sockets`] finds those by their path.
//!
//! The filter is written out here, for every machine in one. The libraries that write them end a
//! program of 32 bits, which makes the same calls with other numbers.
//!
//! `bwrap` reads the filter from a descriptor that it inherits, and so does every other program
//! that starts while the descriptor is open. A box that had the one of another could read from it,
//! and the other `bwrap` would find the filter begun, or nothing. So a box starts alone, for as
//! long as its filter is open.

/// The families of socket that a box makes: Unix, IPv4, IPv6, and netlink, which tells a program
/// the addresses of its own network.
const FAMILIES: [u32; 4] = [1, 2, 10, 16];

/// `EAFNOSUPPORT`: the kernel has no such family.
const NO_SUCH_FAMILY: u32 = 97;

/// `ENOSYS`: the kernel has no such call.
const NO_SUCH_CALL: u32 = 38;

/// How one architecture numbers the calls that the filter looks at.
struct Calls {
    /// What the kernel calls the architecture in a filter: `AUDIT_ARCH_*`.
    architecture: u32,
    socket: &'static [u32],
    io_uring_setup: &'static [u32],
    /// The old call that makes every kind of socket, and takes the family behind a pointer.
    socketcall: Option<u32>,
}

/// The bit of the calls of x32, the programs of 32 bits with the registers of 64.
const X32: u32 = 0x4000_0000;

/// The architectures that Yunta runs on, and those of 32 bits that they run too.
const ARCHITECTURES: [Calls; 4] = [
    // x86_64
    Calls {
        architecture: 0xC000_003E,
        socket: &[41, X32 | 41],
        io_uring_setup: &[425, X32 | 425],
        socketcall: None,
    },
    // i386
    Calls {
        architecture: 0x4000_0003,
        socket: &[359],
        io_uring_setup: &[425],
        socketcall: Some(102),
    },
    // aarch64
    Calls {
        architecture: 0xC000_00B7,
        socket: &[198],
        io_uring_setup: &[425],
        socketcall: None,
    },
    // arm
    Calls {
        architecture: 0x4000_0028,
        socket: &[281],
        io_uring_setup: &[425],
        socketcall: None,
    },
];

/// One instruction of a filter: `struct sock_filter`. The two jumps count instructions from the
/// next one.
#[derive(Debug, Clone, Copy)]
struct Instruction {
    code: u16,
    then: u8,
    otherwise: u8,
    value: u32,
}

/// `BPF_LD | BPF_W | BPF_ABS`: reads what is at a place of the call.
const LOAD: u16 = 0x20;
/// `BPF_JMP | BPF_JEQ | BPF_K`: compares what was read with a value.
const JUMP_IF_EQUAL: u16 = 0x15;
/// `BPF_RET | BPF_K`: ends with an answer.
const RETURN: u16 = 0x06;

/// Where `struct seccomp_data` has the number of the call.
const NUMBER: u32 = 0;
/// Where it has the architecture.
const ARCHITECTURE: u32 = 4;
/// Where it has the low half of the first argument.
const FIRST_ARGUMENT: u32 = 16;

/// `SECCOMP_RET_ALLOW`: the call goes on.
const ALLOW: u32 = 0x7fff_0000;
/// `SECCOMP_RET_ERRNO`: the call fails with the error in the low half.
const FAIL_WITH: u32 = 0x0005_0000;

const fn load(place: u32) -> Instruction {
    Instruction {
        code: LOAD,
        then: 0,
        otherwise: 0,
        value: place,
    }
}

const fn answer(value: u32) -> Instruction {
    Instruction {
        code: RETURN,
        then: 0,
        otherwise: 0,
        value,
    }
}

/// `body`, which runs only when what was read is `value`.
fn when(value: u32, body: &[Instruction]) -> Vec<Instruction> {
    let test = Instruction {
        code: JUMP_IF_EQUAL,
        then: 0,
        otherwise: u8::try_from(body.len()).unwrap_or(u8::MAX),
        value,
    };
    [&[test], body].concat()
}

/// `body`, which runs only for the call `number`.
fn for_call(number: u32, body: &[Instruction]) -> Vec<Instruction> {
    [vec![load(NUMBER)], when(number, body)].concat()
}

/// The part of the filter for one architecture, which answers every call.
fn of_one_architecture(calls: &Calls) -> Vec<Instruction> {
    let mut of_a_socket = vec![load(FIRST_ARGUMENT)];
    for family in FAMILIES {
        of_a_socket.extend(when(family, &[answer(ALLOW)]));
    }
    of_a_socket.push(answer(FAIL_WITH | NO_SUCH_FAMILY));

    let mut all = Vec::new();
    for number in calls.socket {
        all.extend(for_call(*number, &of_a_socket));
    }
    for number in calls.io_uring_setup {
        all.extend(for_call(*number, &[answer(FAIL_WITH | NO_SUCH_CALL)]));
    }
    if let Some(number) = calls.socketcall {
        // Its first argument says what it does, and 1 makes a socket.
        let mut makes_one = vec![load(FIRST_ARGUMENT)];
        makes_one.extend(when(1, &[answer(FAIL_WITH | NO_SUCH_FAMILY)]));
        all.extend(for_call(number, &makes_one));
    }
    all.push(answer(ALLOW));
    all
}

/// The filter as the kernel reads it.
fn filter() -> Vec<u8> {
    let mut all = Vec::new();
    for calls in &ARCHITECTURES {
        all.push(load(ARCHITECTURE));
        all.extend(when(calls.architecture, &of_one_architecture(calls)));
    }
    all.push(answer(ALLOW));
    all.iter()
        .flat_map(|instruction| {
            let Instruction {
                code,
                then,
                otherwise,
                value,
            } = instruction;
            let [code_low, code_high] = code.to_ne_bytes();
            let [a, b, c, d] = value.to_ne_bytes();
            [code_low, code_high, *then, *otherwise, a, b, c, d]
        })
        .collect()
}

/// The filter in a descriptor for the one `bwrap` that starts while this lives.
#[cfg(target_os = "linux")]
pub(crate) struct OpenFilter {
    file: std::fs::File,
    _alone: std::sync::MutexGuard<'static, ()>,
}

#[cfg(target_os = "linux")]
impl OpenFilter {
    /// Waits for the box that is starting, if there is one.
    pub(crate) fn new() -> std::io::Result<Self> {
        use std::io::{Seek, Write};
        static STARTING: yunta_blocking::Mutex<()> = yunta_blocking::Mutex::new(());

        let alone = STARTING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Without `CLOEXEC`, because this is the way it reaches `bwrap`.
        let file = rustix::fs::memfd_create("seccomp", rustix::fs::MemfdFlags::empty())?;
        let mut file = std::fs::File::from(file);
        file.write_all(&filter())?;
        file.rewind()?;
        Ok(Self {
            file,
            _alone: alone,
        })
    }

    /// What tells `bwrap` where its filter is.
    pub(crate) fn arguments(&self) -> [String; 2] {
        use std::os::fd::AsRawFd;
        ["--seccomp".to_string(), self.file.as_raw_fd().to_string()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the kernel answers to a call, reading the filter as the kernel does.
    fn answer_to(architecture: u32, number: u32, first: u32) -> u32 {
        let bytes = filter();
        let (mut at, mut read) = (0usize, 0u32);
        loop {
            let one = &bytes[at * 8..at * 8 + 8];
            let code = u16::from_ne_bytes([one[0], one[1]]);
            let value = u32::from_ne_bytes([one[4], one[5], one[6], one[7]]);
            at += 1;
            match code {
                LOAD => {
                    read = match value {
                        NUMBER => number,
                        ARCHITECTURE => architecture,
                        FIRST_ARGUMENT => first,
                        other => panic!("a filter finds nothing at {other}"),
                    }
                }
                JUMP_IF_EQUAL => at += usize::from(if read == value { one[2] } else { one[3] }),
                RETURN => return value,
                other => panic!("unknown instruction {other:#x}"),
            }
        }
    }

    #[test]
    fn a_box_makes_the_sockets_that_programs_use_and_no_other() {
        const VSOCK: u32 = 40;
        const PACKET: u32 = 17;
        for calls in &ARCHITECTURES {
            let name = calls.architecture;
            for number in calls.socket {
                for family in FAMILIES {
                    assert_eq!(
                        answer_to(name, *number, family),
                        ALLOW,
                        "{name:#x} {family}"
                    );
                }
                for family in [VSOCK, PACKET] {
                    let refused = FAIL_WITH | NO_SUCH_FAMILY;
                    assert_eq!(
                        answer_to(name, *number, family),
                        refused,
                        "{name:#x} {family}"
                    );
                }
            }
            for number in calls.io_uring_setup {
                let refused = FAIL_WITH | NO_SUCH_CALL;
                assert_eq!(answer_to(name, *number, 8), refused, "{name:#x}");
            }
            // Any other call goes on, whatever its first argument is.
            for number in [0, 1, 56, 59, 221, 426, 9999] {
                assert_eq!(answer_to(name, number, VSOCK), ALLOW, "{name:#x} {number}");
            }
        }
        let [_, i386, ..] = &ARCHITECTURES;
        let old_call = i386.socketcall.unwrap();
        assert_eq!(
            answer_to(i386.architecture, old_call, 1),
            FAIL_WITH | NO_SUCH_FAMILY
        );
        assert_eq!(
            answer_to(i386.architecture, old_call, 9),
            ALLOW,
            "it still sends"
        );
        let riscv = 0xC000_00F3;
        assert_eq!(
            answer_to(riscv, 198, VSOCK),
            ALLOW,
            "an unknown machine runs as before"
        );
    }
}
