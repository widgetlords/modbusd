use std::cmp::max;
use std::fs::{OpenOptions, remove_file};
use std::io::IsTerminal;
use std::os::fd::AsFd;
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::time::{Duration, Instant};

use clap::Parser;
use gpiod::{Active, Bias, Drive, Options};
use log::debug;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::pty::{self, PtyMaster};
use nix::sys::termios::{self, SetArg, cfmakeraw};
use nix::sys::termios::{BaudRate, ControlFlags, Termios, cfgetispeed};
use nix::unistd::{read, write};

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
    let baud = match cfgetispeed(cfg) {
        BaudRate::B0 => 0,
        BaudRate::B50 => 50,
        BaudRate::B75 => 75,
        BaudRate::B110 => 110,
        BaudRate::B134 => 134,
        BaudRate::B150 => 150,
        BaudRate::B200 => 200,
        BaudRate::B300 => 300,
        BaudRate::B600 => 600,
        BaudRate::B1200 => 1200,
        BaudRate::B1800 => 1800,
        BaudRate::B2400 => 2400,
        BaudRate::B4800 => 4800,
        BaudRate::B9600 => 9600,
        BaudRate::B19200 => 19200,
        BaudRate::B38400 => 38400,
        BaudRate::B57600 => 57600,
        BaudRate::B115200 => 115200,
        BaudRate::B230400 => 230400,
        BaudRate::B460800 => 460800,
        BaudRate::B576000 => 576000,
        BaudRate::B921600 => 921600,
        BaudRate::B1000000 => 1000000,
        BaudRate::B1152000 => 1152000,
        BaudRate::B1500000 => 1500000,
        BaudRate::B2000000 => 2000000,
        BaudRate::B2500000 => 2500000,
        BaudRate::B3000000 => 3000000,
        BaudRate::B3500000 => 3500000,
        BaudRate::B4000000 => 4000000,
        _ => todo!(),
    };
    let stop_bits = match cfg.control_flags.contains(ControlFlags::CSTOPB) {
        true => 2,
        false => 1,
    };
    let data_bits = if cfg.control_flags.contains(ControlFlags::CS8) {
        8
    } else if cfg.control_flags.contains(ControlFlags::CS7) {
        7
    } else if cfg.control_flags.contains(ControlFlags::CS6) {
        6
    } else {
        5
    };
    let parity = cfg.control_flags.contains(ControlFlags::PARENB) as u64;
    1_000_000_000 * (1 + data_bits + parity + stop_bits) / baud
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
        .custom_flags(libc::O_NOCTTY)
        .open(args.stty)
        .expect("failed to open uart");

    if !uart.is_terminal() {
        panic!("stty is not a terminal");
    }

    let mut initial: Termios = unsafe { std::mem::zeroed() };
    cfmakeraw(&mut initial);
    let pty = pty::openpty(None, &initial).expect("failed to create PTY");
    let _ = remove_file(&args.vtty);
    let master = unsafe { PtyMaster::from_owned_fd(pty.master) };
    let pts_name = pty::ptsname_r(&master).expect("failed to get PTS name");
    symlink(pts_name, args.vtty).expect("failed to symlink vtty");

    let mut pollfds = [
        PollFd::new(master.as_fd(), PollFlags::POLLIN),
        PollFd::new(uart.as_fd(), PollFlags::POLLIN),
    ];

    loop {
        poll(&mut pollfds, PollTimeout::NONE).expect("unable to poll");

        if pollfds[0].revents().is_some_and(|x| x == PollFlags::POLLIN) {
            let cfg = termios::tcgetattr(&master).expect("failed to read config from master");
            termios::tcsetattr(&uart, SetArg::TCSANOW, &cfg).expect("failed to set config of UART");
            let interframe_delay = max(
                Duration::from_micros(1750),
                Duration::from_nanos(get_byte_time(&cfg) * 7 / 2),
            );

            line.set_values(&[true]).expect("unable to set GPIO");
            debug!("enabled tx");

            loop {
                let mut buffer = [0u8; 256];
                let rr = read(&master, &mut buffer).expect("unable to read");
                debug!("read {} bytes: {:?}", rr, &buffer[..rr]);
                debug_assert_ne!(rr, 0);
                let start = Instant::now();
                let wr = write(&uart, &buffer[0..rr]).expect("unable to write");
                debug_assert_eq!(wr, rr);

                // tcdrain() is horribly slow, taking ~20ms longer than expected which means the response gets clobbered.
                // So we calculate the expected transmission time and wait.
                let elapsed = Instant::now() - start;
                let to_sleep = Duration::from_nanos(get_byte_time(&cfg) * wr as u64) - elapsed
                    + interframe_delay;
                let r = poll::<PollTimeout>(
                    &mut pollfds[0..0],
                    to_sleep.try_into().expect("invalid poll timeout"),
                )
                .expect("unable to poll");
                if r == 0 {
                    debug!("timed out waiting for data");
                    break;
                }
            }

            line.set_values(&[false]).expect("unable to set GPIO");
            debug!("disabled tx");
        }

        if pollfds[1].revents().is_some_and(|x| x == PollFlags::POLLIN) {
            let mut buffer = [0u8; 256];
            let r = read(&uart, &mut buffer).expect("unable to read");
            debug_assert_ne!(r, 0);
            if r == 0 {
                continue;
            }

            let mut buffer = &buffer[0..r];
            loop {
                let r = write(&master, buffer).expect("unable to write");
                buffer = &buffer[r..];
                if buffer.len() == 0 {
                    break;
                }
            }
        }
    }
}
