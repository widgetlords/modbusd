use std::cmp::max;
use std::fs::{OpenOptions, remove_file};
use std::io::{IoSlice, IsTerminal};
use std::mem::{MaybeUninit, transmute};
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::thread::sleep;
use std::time::Duration;

use clap::Parser;
use fuse_abi::os::{
    CUSE_UNRESTRICTED_IOCTL, FUSE_IOCTL_COMPAT, FUSE_IOCTL_RETRY, FUSE_KERNEL_MINOR_VERSION,
    FUSE_KERNEL_VERSION, FUSE_MIN_READ_BUFFER, FUSE_POLL_SCHEDULE_NOTIFY, cuse_init_out,
    fuse_in_header, fuse_ioctl_in, fuse_ioctl_iovec, fuse_ioctl_out, fuse_opcode, fuse_open_in,
    fuse_open_out, fuse_out_header, fuse_poll_in, fuse_poll_out, fuse_read_in, fuse_write_in,
    fuse_write_out,
};
use gpiod::{Active, Bias, Drive, Options};
use linux_raw_sys::errno::EINVAL;
use linux_raw_sys::general::{O_NOCTTY, termios};
use linux_raw_sys::ioctl::{TCFLSH, TCGETS, TCSETS};
use log::{debug, warn};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{read, write, writev};
use rustix::ioctl::{self, Ioctl, ioctl};
use rustix::termios::{ControlModes, Termios, tcflush, tcgetattr};
use zerocopy::{FromBytes, IntoBytes};

#[derive(Parser)]
struct Arguments {
    #[arg(short, long, default_value_t = String::from("/dev/ttyAMA1"))]
    stty: String,

    #[arg(short, long, default_value_t = String::from("/tmp/modbus"))]
    vtty: String,

    #[arg(short, long, default_value_t = 18)]
    driver: u32,

    #[arg(short, long, default_value_t = 0)]
    chip: u32,
}

fn get_byte_time(cfg: &Termios) -> u64 {
    let baud = cfg.output_speed() as u64;
    let stop_bits = match cfg.control_modes.contains(ControlModes::CSTOPB) {
        true => 2,
        false => 1,
    };
    let data_bits = if cfg.control_modes.contains(ControlModes::CS8) {
        8
    } else if cfg.control_modes.contains(ControlModes::CS7) {
        7
    } else if cfg.control_modes.contains(ControlModes::CS6) {
        6
    } else {
        5
    };
    let parity = cfg.control_modes.contains(ControlModes::PARENB) as u64;
    1_000_000_000 * (1 + data_bits + parity + stop_bits) / baud
}

struct TcgetsIoctl([u8; size_of::<termios>()]);

impl TcgetsIoctl {
    fn new() -> Self {
        Self([0; size_of::<termios>()])
    }
}

unsafe impl Ioctl for TcgetsIoctl {
    type Output = [u8; size_of::<termios>()];

    const IS_MUTATING: bool = true;

    fn opcode(&self) -> ioctl::Opcode {
        TCGETS
    }

    fn as_ptr(&mut self) -> *mut rustix::ffi::c_void {
        (&raw mut self.0) as *mut rustix::ffi::c_void
    }

    unsafe fn output_from_ptr(
        _out: ioctl::IoctlOutput,
        extract_output: *mut rustix::ffi::c_void,
    ) -> rustix::io::Result<Self::Output> {
        let mut dest = [0u8; size_of::<Self::Output>()];
        dest.copy_from_slice(unsafe {
            std::slice::from_raw_parts(extract_output as *const u8, size_of::<Self::Output>())
        });
        Ok(dest)
    }
}

struct TcsetsIoctl([u8; size_of::<termios>()]);

impl TcsetsIoctl {
    fn new(term: [u8; size_of::<termios>()]) -> Self {
        Self(term)
    }
}

unsafe impl Ioctl for TcsetsIoctl {
    type Output = ();

    const IS_MUTATING: bool = false;

    fn opcode(&self) -> ioctl::Opcode {
        TCSETS
    }

    fn as_ptr(&mut self) -> *mut rustix::ffi::c_void {
        (&raw mut self.0) as *mut rustix::ffi::c_void
    }

    unsafe fn output_from_ptr(
        _out: ioctl::IoctlOutput,
        _extract_output: *mut rustix::ffi::c_void,
    ) -> rustix::io::Result<Self::Output> {
        Ok(())
    }
}

fn main() {
    env_logger::init();
    let args = Arguments::parse();

    let chip =
        gpiod::Chip::new(format!("/dev/gpiochip{}", args.chip)).expect("failed to open gpiochip");
    let line = chip
        .request_lines(
            Options::output(&[args.driver])
                .active(Active::High)
                .bias(Bias::Disable)
                .drive(Drive::PushPull)
                .values(&[false])
                .consumer("modbusd"),
        )
        .expect("failed to request gpio line");

    let uart = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NOCTTY as i32)
        .open(args.stty)
        .expect("failed to open uart");

    if !uart.is_terminal() {
        panic!("stty is not a terminal");
    }

    let _ = remove_file(&args.vtty);
    symlink("/dev/rs485", args.vtty).expect("failed to symlink vtty");

    let cuse = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/cuse")
        .expect("failed to open CUSE");

    loop {
        let mut request = [MaybeUninit::uninit(); FUSE_MIN_READ_BUFFER as usize];
        let (request, _) = read(&cuse, &mut request).expect("unable to read from CUSE");

        let (in_header, buffer) =
            fuse_in_header::ref_from_prefix(&request).expect("unable to parse fuse_in_header");
        if in_header.len as usize != request.len() {
            warn!(
                "fuse_in_header length ({}) differs from read length ({})",
                in_header.len,
                request.len()
            );
        }

        let mut out = Vec::new();
        let mut respond = true;

        let mut init_out = cuse_init_out::default();
        let mut ioctl_iovec = fuse_ioctl_iovec::default();
        let mut ioctl_out = fuse_ioctl_out::default();
        let mut open_out = fuse_open_out::default();
        let mut poll_out = fuse_poll_out::default();
        let mut write_out = fuse_write_out::default();

        let mut read_buffer = [MaybeUninit::uninit(); (FUSE_MIN_READ_BUFFER / 2) as usize];

        let mut error = 0u32;

        let opcode = fuse_opcode::try_from(in_header.opcode).expect("unknown opcode");
        match opcode {
            fuse_opcode::CUSE_INIT => {
                debug!("CUSE_INIT");
                init_out.major = FUSE_KERNEL_VERSION;
                init_out.minor = FUSE_KERNEL_MINOR_VERSION;
                init_out.flags = CUSE_UNRESTRICTED_IOCTL;
                let init_out = IoSlice::new(init_out.as_bytes());
                out.push(init_out);
                let dev_info = IoSlice::new("DEVNAME=rs485\0".as_bytes());
                out.push(dev_info);
            }
            fuse_opcode::FUSE_OPEN => {
                debug!("FUSE_OPEN");
                debug!("nodeid: {:?}", in_header.nodeid);
                let (open_in, _) =
                    fuse_open_in::ref_from_prefix(buffer).expect("unable to parse fuse_open_in");
                open_out.open_flags = open_in.open_flags;
                let open_out = IoSlice::new(open_out.as_bytes());
                out.push(open_out);
            }
            fuse_opcode::FUSE_WRITE => {
                debug!("FUSE_WRITE");
                let (write_in, buffer) =
                    fuse_write_in::ref_from_prefix(buffer).expect("unable to parse fuse_write_in");

                let cfg = tcgetattr(&uart).expect("failed to read config from UART");
                let interframe_delay = max(
                    Duration::from_micros(1750),
                    Duration::from_nanos(get_byte_time(&cfg) * 7 / 2),
                );

                line.set_values(&[true]).expect("unable to set GPIO");
                debug!("enabled tx");

                let data = &buffer[..write_in.size as usize];
                debug!("data: {:?}", data);

                let ret = write(&uart, data).expect("unable to write to UART");
                if ret != data.len() {
                    warn!("partial write to UART");
                }

                // tcdrain() is horribly slow, taking ~20ms longer than expected which means the response gets clobbered.
                // So we calculate the expected transmission time and wait.
                sleep(Duration::from_nanos(get_byte_time(&cfg) * ret as u64) + interframe_delay);

                line.set_values(&[false]).expect("unable to set GPIO");
                debug!("disabled tx");

                write_out.size = ret as u32;

                let write_out = IoSlice::new(write_out.as_bytes());
                out.push(write_out);
            }
            fuse_opcode::FUSE_INTERRUPT => {
                debug!("FUSE_INTERRUPT");
                respond = false;
            }
            fuse_opcode::FUSE_RELEASE => {
                debug!("FUSE_RELEASE");
            }
            fuse_opcode::FUSE_READ => {
                debug!("FUSE_READ");
                let (read_in, _) =
                    fuse_read_in::ref_from_prefix(buffer).expect("unable to parse fuse_read_in");
                debug!("{:?}, remaining data: {:?}", read_in, buffer);

                let read_buffer = &mut read_buffer[..read_in.size as usize];
                let (read_buffer, _) = read(&uart, read_buffer).expect("unable to read from UART");

                let read_out = IoSlice::new(read_buffer);
                out.push(read_out);
            }
            fuse_opcode::FUSE_IOCTL => {
                debug!("FUSE_IOCTL");
                let (ioctl_in, buffer) =
                    fuse_ioctl_in::ref_from_prefix(buffer).expect("unable to parse fuse_ioctl_in");

                if (ioctl_in.flags & FUSE_IOCTL_COMPAT) != 0 {
                    debug!("FUSE_IOCTL_COMPAT set by kernel");
                }

                match ioctl_in.cmd {
                    TCGETS => {
                        debug!("TCGETS: {:?}, data: {:?}", ioctl_in, buffer);

                        if ioctl_in.out_size == 0 {
                            ioctl_out.out_iovs = 1;
                            ioctl_out.flags = FUSE_IOCTL_RETRY;
                        }
                        let ioctl_out = IoSlice::new(ioctl_out.as_bytes());
                        out.push(ioctl_out);

                        if ioctl_in.out_size == 0 {
                            ioctl_iovec.base = ioctl_in.arg;
                            ioctl_iovec.len = size_of::<termios>() as u64;
                            let ioctl_iovec = IoSlice::new(ioctl_iovec.as_bytes());
                            out.push(ioctl_iovec);
                        }

                        if ioctl_in.out_size != 0 {
                            let data = unsafe { ioctl(&uart, TcgetsIoctl::new()) }
                                .expect("failed to call TCGETS on UART");
                            let data_out = &mut read_buffer[..data.len()];
                            let data_out = data_out.write_copy_of_slice(&data);
                            let data_out = IoSlice::new(data_out);
                            out.push(data_out);
                        }
                    }
                    TCSETS => {
                        debug!("TCSETS: {:?}, data: {:?}", ioctl_in, buffer);

                        if ioctl_in.in_size == 0 {
                            ioctl_out.in_iovs = 1;
                            ioctl_out.flags = FUSE_IOCTL_RETRY;
                        }
                        let ioctl_out = IoSlice::new(ioctl_out.as_bytes());
                        out.push(ioctl_out);

                        if ioctl_in.in_size == 0 {
                            ioctl_iovec.base = ioctl_in.arg;
                            ioctl_iovec.len = size_of::<termios>() as u64;
                            let ioctl_iovec = IoSlice::new(ioctl_iovec.as_bytes());
                            out.push(ioctl_iovec);
                        }

                        if ioctl_in.in_size != 0 {
                            let mut data = [0u8; size_of::<termios>()];
                            data.copy_from_slice(buffer);
                            unsafe { ioctl(&uart, TcsetsIoctl::new(data)) }
                                .expect("failed to call TCSETS on UART");
                        }
                    }
                    TCFLSH => {
                        debug!("TCFLSH: {:?}, data: {:?}", ioctl_in, buffer);
                        ioctl_out.result =
                            match tcflush(&uart, unsafe { transmute(ioctl_in.arg as u32) }) {
                                Ok(_) => 0,
                                Err(e) => e.raw_os_error(),
                            };
                        let ioctl_out = IoSlice::new(ioctl_out.as_bytes());
                        out.push(ioctl_out);
                    }
                    _ => {
                        debug!("unknown IOCTL: {:?}", ioctl_in.cmd);
                        error = EINVAL;
                    }
                }
            }
            fuse_opcode::FUSE_POLL => {
                debug!("FUSE_POLL");
                let (poll_in, buffer) =
                    fuse_poll_in::ref_from_prefix(buffer).expect("unable to parse fuse_poll_in");
                debug!("{:?}, remaining data: {:?}", poll_in, buffer);
                if poll_in.flags & FUSE_POLL_SCHEDULE_NOTIFY != 0 {
                    debug!("FUSE_POLL_SCHEDULE_NOTIFY set");
                }
                let mut fds = [PollFd::new(
                    &uart,
                    PollFlags::from_bits_truncate(poll_in.events as u16),
                )];
                let _ = poll(&mut fds, Some(&Timespec::default())).expect("unable to poll UART");
                poll_out.revents = fds[0].revents().bits() as u32;
                let poll_out = IoSlice::new(poll_out.as_bytes());
                out.push(poll_out);
            }
            _ => panic!("unhandled opcode: {:?}", opcode as u32),
        }

        if respond {
            let mut out_header = fuse_out_header::default();
            out_header.unique = in_header.unique;
            out_header.error = -(error as i32);
            out_header.len =
                (size_of::<fuse_out_header>() + out.iter().fold(0, |acc, x| acc + x.len())) as u32;
            let out_header = IoSlice::new(out_header.as_bytes());
            out.insert(0, out_header);
            let _ = writev(&cuse, &out).expect("unable to write to CUSE");
        }
    }
}
