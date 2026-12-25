//! The parts of `hw01`, each of which runs alone, the short and safe ones first; and what the
//! owner reads before one starts: what it does, what it makes, what it downloads, the disk and the
//! time it takes, and whether it asks for anything.

use std::fmt::Write as _;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use clap::ValueEnum;

use super::pins::{Image, Pins};

/// One part, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum Part {
    /// The Mac itself and the cost of a journal commit: no VM.
    Host,
    /// Tart folders: a missing, a second, a renamed and an unmounted one. No image.
    Homes,
    /// Tart, the guest and the registry with the Linux image.
    Linux,
    /// The adapters' own contracts, with the Linux image.
    Contracts,
    /// The Keychain.
    Keychain,
    /// The macOS image.
    Macos,
    /// launchd: mayfly's own service, and a VM as the user `--service-user` names. Never in `--all`.
    Service,
}

/// What a real Mac measured, as a report said it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measured {
    /// `seconds` of the part.
    pub seconds: u64,
    /// `disk_used_peak_bytes` of the part.
    pub disk: u64,
}

/// What the owner is told of a part.
struct About {
    does: &'static str,
    makes: &'static str,
    /// The images it pulls: Linux, macOS.
    images: (bool, bool),
    /// What it downloads besides.
    also: &'static str,
    asks: &'static str,
    measured: Option<Measured>,
}

/// Every part, in the order they run.
pub const ALL: [Part; 7] = [
    Part::Host,
    Part::Homes,
    Part::Linux,
    Part::Contracts,
    Part::Keychain,
    Part::Macos,
    Part::Service,
];

const NOTHING: &str = "nothing";
const CRATES: &str = "Rust crates this checkout has not fetched yet";
const RUNNER: &str = "GitHub's runner package, inside the VM (size not measured), and Rust crates \
     this checkout has not fetched yet";

impl Part {
    /// Its name on the command line and in the report.
    pub fn name(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Homes => "homes",
            Self::Linux => "linux",
            Self::Contracts => "contracts",
            Self::Keychain => "keychain",
            Self::Macos => "macos",
            Self::Service => "service",
        }
    }

    /// `measured` holds only what a report from a real Mac said; none has been taken in yet.
    fn about(self) -> About {
        match self {
            Self::Host => About {
                does: "reads the Mac's sleep settings, asks launchd about a job that does not \
                       exist, runs `mayfly doctor` without a configuration, and times journal \
                       commits",
                makes: "one journal in the run's folder; builds mayfly and a test in this \
                        checkout's target/",
                images: (false, false),
                also: CRATES,
                asks: NOTHING,
                measured: None,
            },
            Self::Homes => About {
                does: "lists, makes, renames and deletes empty VMs, never started, in Tart folders \
                       of its own; mounts a small disk image, unmounts it and looks again",
                makes: "those folders and the disk image in the run's folder; the volume \
                        /Volumes/mayfly-hw01-<run id> while it is mounted",
                images: (false, false),
                also: NOTHING,
                asks: "macOS may ask whether this terminal may use files on a removable volume: \
                       allow it",
                measured: None,
            },
            Self::Linux => About {
                does: "pulls the Linux image, clones, starts, stops and deletes VMs of it, runs \
                       commands in them, puts mayfly's launcher into one, and starts a small script \
                       in two VMs, where a job's runner would be, and asks both for two minutes how \
                       it is doing; runs one VM in a second Tart folder of its own and renames that \
                       folder meanwhile; pushes the image to a registry on 127.0.0.1 and pulls it \
                       from there, also twice at once",
                makes: "VMs, images, the launchers and the registry's files in the run's folder; \
                        builds the launchers in this checkout's target/",
                images: (true, false),
                also: RUNNER,
                asks: NOTHING,
                measured: None,
            },
            Self::Contracts => About {
                does: "runs mayfly's own tests of its Tart adapter against real Tart",
                makes: "as `linux`, and test programs in this checkout's target/",
                images: (true, false),
                also: RUNNER,
                asks: NOTHING,
                measured: None,
            },
            Self::Keychain => About {
                does: "makes a keychain of its own, puts it on your search list while it runs, \
                       reads from it, locks it and reads again",
                makes: "that keychain in the run's folder; test programs in this checkout's target/",
                images: (false, false),
                also: CRATES,
                asks: "macOS may show a dialog for the keychain it locked: press Cancel",
                measured: None,
            },
            Self::Macos => About {
                does: "pulls the macOS image, starts up to three VMs of it at once, puts \
                       mayfly's launcher and a runner into one, and lets it start a script there as \
                       if it were a runner",
                makes: "VMs, the image and the launchers in the run's folder; builds the launchers \
                        in this checkout's target/",
                images: (false, true),
                also: RUNNER,
                asks: NOTHING,
                measured: None,
            },
            Self::Service => About {
                does: "installs mayfly's real service for you, keeps it from starting, lets it \
                       start, stops it, starts it again and uninstalls it; unloads a job whose VM \
                       has to go on; with `--service-user` starts a VM from launchd as that user",
                makes: "the files of the service: io.github.pzmi.mayfly.plist in \
                        ~/Library/LaunchAgents, service.json and places.json in \
                        ~/Library/Application Support/mayfly, mayflyd.log in \
                        ~/Library/Logs/mayfly; it does not start where one of them is there. With \
                        `--service-user` a folder /private/tmp/mayfly-hw01-<run id>-service.<random> \
                        and a file /Library/LaunchDaemons/dev.mayfly.hw01.<run id>.plist. All of it \
                        is removed at the end. Builds mayfly and the launchers in this checkout's \
                        target/",
                images: (true, false),
                also: CRATES,
                asks: "a second yes, at a terminal, before anything starts; with `--service-user` \
                       also your password, for sudo, and each command that uses it is named first",
                measured: None,
            },
        }
    }

    /// Whether it puts mayfly's launcher into a guest, and so builds it first.
    pub fn builds_launchers(self) -> bool {
        !matches!(self, Self::Host | Self::Homes | Self::Keychain)
    }

    /// The images it pulls: Linux, macOS.
    fn images(self) -> (bool, bool) {
        self.about().images
    }
}

/// The parts that are named, by themselves, by `all` or by the older flags, each once, in the order
/// they run. `all` leaves out `service`, which has to be named. Pinned by
/// `tests::should_leave_out_the_service_part_when_all_are_chosen`.
pub fn select(named: &[Part], all: bool, macos: bool, service_user: Option<&str>) -> Vec<Part> {
    ALL.into_iter()
        .filter(|part| {
            named.contains(part)
                || match part {
                    Part::Service => service_user.is_some(),
                    Part::Macos => all || macos,
                    _ => all,
                }
        })
        .collect()
}

/// `bytes` in decimal GB, as Finder counts them.
pub fn gigabytes(bytes: u64) -> String {
    let tenths = bytes.div_ceil(100_000_000);
    format!("{}.{} GB", tenths / 10, tenths % 10)
}

fn minutes(seconds: u64) -> String {
    format!("about {} min", seconds.div_ceil(60))
}

/// Images an earlier run kept: its folder and their references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    /// The run's folder.
    pub folder: PathBuf,
    /// `<repository>@<digest>` of each.
    pub images: Vec<String>,
    /// The disk that folder takes.
    pub bytes: u64,
}

/// What `parts` download in images, each once however many parts use it, and none that is `kept`.
pub fn download_bytes(parts: &[Part], pins: &Pins, kept: Option<&Kept>) -> u64 {
    let (linux, macos) = parts.iter().fold((false, false), |(l, m), part| {
        let (linux, macos) = part.images();
        (l || linux, m || macos)
    });
    let of = |wanted: bool, image: &Image| {
        let there = kept.is_some_and(|k| k.images.contains(&image.reference()));
        if wanted && !there {
            image.size_bytes
        } else {
            0
        }
    };
    of(linux, &pins.linux).saturating_add(of(macos, &pins.macos))
}

/// What the owner reads of `parts`. Pinned by
/// `tests::should_say_what_each_part_does_and_costs_when_the_plan_is_printed`.
pub fn describe(parts: &[Part], pins: &Pins) -> String {
    let mut out = String::new();
    for part in parts {
        let about = part.about();
        let image = |name: &str, bytes| format!("the {name} image, {}", gigabytes(bytes));
        let mut downloads = Vec::new();
        if about.images.0 {
            downloads.push(image("Linux", pins.linux.size_bytes));
        }
        if about.images.1 {
            downloads.push(image("macOS", pins.macos.size_bytes));
        }
        if about.also != NOTHING || downloads.is_empty() {
            downloads.push(about.also.to_owned());
        }
        let (time, disk) = about.measured.map_or_else(
            || ("not measured".to_owned(), "not measured".to_owned()),
            |m| (minutes(m.seconds), gigabytes(m.disk)),
        );
        let _infallible = write!(
            out,
            "{}\n  does       {}\n  makes      {}\n  downloads  {}\n  disk       {disk}\n  \
             time       {time}\n  asks for   {}\n",
            part.name(),
            about.does,
            about.makes,
            downloads.join("; "),
            about.asks,
        );
    }
    out
}

/// The whole of what is printed before `parts` start.
pub fn plan(
    parts: &[Part],
    pins: &Pins,
    free: u64,
    kept: Option<&Kept>,
    keep_in: Option<&Path>,
) -> String {
    let mut out = describe(parts, pins);
    let bytes = download_bytes(parts, pins, kept);
    let _infallible = writeln!(out, "\nFree disk space: {}.", gigabytes(free));
    if let Some(kept) = kept {
        let _infallible = writeln!(
            out,
            "The images an earlier run kept in {}, {}, are used again.",
            kept.folder.display(),
            gigabytes(kept.bytes)
        );
    }
    if bytes > 0 {
        let _infallible = writeln!(
            out,
            "These parts download {} of images, once for all of them; unpacked they take more.",
            gigabytes(bytes)
        );
    }
    let least = least_bytes(parts, pins, kept);
    if least > 0 {
        let _infallible = writeln!(
            out,
            "They need more than {} of disk while they run; how much more is not measured.",
            gigabytes(least)
        );
    }
    if let Some(folder) = keep_in.or(kept.map(|kept| kept.folder.as_path())) {
        let _infallible = writeln!(
            out,
            "Images stay in {} until `cargo xtask hw01 --cleanup` removes them.",
            folder.display()
        );
    } else if bytes > 0 {
        out.push_str(
            "They are deleted at the end, so a later run downloads them again; \
             `--keep-downloads` keeps them, in a folder of their own in your home folder.\n",
        );
    }
    let _infallible = writeln!(
        out,
        "The run stops and cleans up when less than {} of disk would stay free.\nThis Mac is kept \
         awake until the run ends (`caffeinate`).",
        gigabytes(super::disk::RESERVE)
    );
    out.push_str(
        "Everything else these parts make is deleted at the end, or after Ctrl-C. Your own Tart \
         folder is not used.\nNothing is sent anywhere: the run ends in one report file, which you \
         can read and then send yourself.\n",
    );
    out
}

/// The least disk `parts` take at once: each image as pulled, once more in the run's registry, and
/// once more in the home of a contract's world, each counted as large as its download, the one size
/// known beforehand. Unpacked an image is larger, how much is not measured.
fn least_bytes(parts: &[Part], pins: &Pins, kept: Option<&Kept>) -> u64 {
    let has = |part| parts.contains(&part);
    let copies = |pushed: bool| u64::from(pushed) + u64::from(has(Part::Contracts) && pushed);
    // `linux` pulls the registry's twice at once, before `contracts` has a home of its own
    let linux = if has(Part::Linux) {
        3
    } else {
        copies(has(Part::Contracts))
    };
    let macos = copies(has(Part::Macos) && has(Part::Contracts));
    download_bytes(parts, pins, kept)
        .saturating_add(pins.linux.size_bytes.saturating_mul(linux))
        .saturating_add(pins.macos.size_bytes.saturating_mul(macos))
}

/// Why `parts` cannot fit in `free` bytes: less than the least they take and the `reserve` that stays
/// free. Pinned by
/// `tests::should_refuse_to_start_when_the_images_do_not_fit`.
///
/// # Errors
/// They cannot.
pub fn fits(
    parts: &[Part],
    pins: &Pins,
    free: u64,
    reserve: u64,
    kept: Option<&Kept>,
) -> Result<(), String> {
    let bytes = least_bytes(parts, pins, kept);
    if bytes.saturating_add(reserve) <= free {
        return Ok(());
    }
    Err(format!(
        "these parts need at least {} of disk, beside {} that stay free, and {} are free: make room \
         and start again",
        gigabytes(bytes),
        gigabytes(reserve),
        gigabytes(free)
    ))
}

/// Whether to start: `--yes`, or `y` or `yes` typed at a terminal. Pinned by
/// `tests::should_start_only_on_a_yes_when_the_owner_is_asked`.
///
/// # Errors
/// There is no terminal to ask at, and no `--yes`.
pub fn confirmed(
    yes: bool,
    terminal: bool,
    input: &mut dyn BufRead,
    out: &mut dyn std::io::Write,
) -> Result<bool, String> {
    if yes {
        return Ok(true);
    }
    if !terminal {
        return Err("no terminal to ask at: `--yes` starts without asking".to_owned());
    }
    asked("Start? [y/N] ", input, out)
}

/// Whether to install the service: only by a yes typed at a terminal, never by `--yes`. Pinned by
/// `tests::should_ask_for_the_service_by_itself_when_yes_was_given`.
///
/// # Errors
/// There is no terminal to ask at.
pub fn confirmed_service(
    terminal: bool,
    input: &mut dyn BufRead,
    out: &mut dyn std::io::Write,
) -> Result<bool, String> {
    if !terminal {
        return Err(
            "the part `service` asks for a yes of its own, and there is no terminal to ask at"
                .to_owned(),
        );
    }
    asked("Install it? [y/N] ", input, out)
}

fn asked(
    question: &str,
    input: &mut dyn BufRead,
    out: &mut dyn std::io::Write,
) -> Result<bool, String> {
    let _nobody_reads = out.write_all(question.as_bytes());
    let mut answer = String::new();
    input.read_line(&mut answer).map_err(|e| e.to_string())?;
    Ok(["y", "yes"].contains(&answer.trim().to_ascii_lowercase().as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hw01::disk::RESERVE;
    use crate::hw01::pins::Runner;

    fn pins() -> Pins {
        let image = |name: &str, size_bytes| Image {
            repository: format!("registry.example/{name}"),
            digest: format!("sha256:{}", "a".repeat(64)),
            size_bytes,
        };
        Pins {
            linux: image("linux", 3_058_088_661),
            macos: image("macos", 25_411_969_700),
            runner: Runner::default(),
        }
    }

    #[test]
    fn should_leave_out_the_service_part_when_all_are_chosen() {
        // given
        let user = Some("runner");

        // when
        let all = select(&[], true, false, None);
        let two = select(&[Part::Homes, Part::Host, Part::Homes], false, false, None);
        let flags = select(&[], false, true, user);
        let nobody = select(&[Part::Service], false, false, None);

        // then
        assert_eq!(all, ALL[..6].to_vec());
        assert_eq!(two, [Part::Host, Part::Homes]);
        assert_eq!(flags, [Part::Macos, Part::Service]);
        assert_eq!(nobody, [Part::Service]);
    }

    #[test]
    fn should_say_what_each_part_does_and_costs_when_the_plan_is_printed() {
        // given
        let free = 100_000_000_000;

        // when
        let short = plan(&[Part::Host, Part::Homes], &pins(), free, None, None);
        let long = plan(&ALL, &pins(), free, None, None);
        let keeping = plan(&ALL, &pins(), free, None, Some(Path::new("/Users/x/kept")));
        let linux = Kept {
            folder: PathBuf::from("/tmp/run"),
            images: vec![pins().linux.reference()],
            bytes: 7_000_000_000,
        };
        let kept = plan(&ALL, &pins(), free, Some(&linux), None);

        // then
        assert_eq!(
            short.matches("time       not measured").count(),
            2,
            "{short}"
        );
        assert_eq!(short.matches("asks for   nothing").count(), 1, "{short}");
        assert!(short.contains("asks for   macOS may ask"), "{short}");
        assert!(!short.contains("the Linux image"), "{short}");
        assert!(short.contains("Free disk space: 100.0 GB."), "{short}");
        assert!(short.contains("This Mac is kept awake until"), "{short}");
        assert!(
            short.contains("stops and cleans up when less than 10.0 GB"),
            "{short}"
        );
        assert!(long.contains("the Linux image, 3.1 GB"), "{long}");
        assert!(
            long.contains("download 28.5 GB of images, once for all"),
            "{long}"
        );
        assert!(
            long.contains("asks for   a second yes, at a terminal"),
            "{long}"
        );
        assert!(long.contains("--keep-downloads` keeps them"), "{long}");
        assert!(
            keeping.contains("Images stay in /Users/x/kept until"),
            "{keeping}"
        );
        assert!(
            kept.contains("kept in /tmp/run, 7.0 GB, are used again"),
            "{kept}"
        );
        assert!(kept.contains("download 25.5 GB of images"), "{kept}");
        assert!(
            kept.contains("until `cargo xtask hw01 --cleanup`"),
            "{kept}"
        );
    }

    #[test]
    fn should_refuse_to_start_when_the_images_do_not_fit() {
        // given
        let free = 4_000_000_000;

        // when
        let service = fits(&[Part::Service], &pins(), free, 0, None);
        // pulled, in the registry, and pulled from there twice at once
        let linux = fits(
            &[Part::Linux, Part::Contracts],
            &pins(),
            22_300_000_000,
            RESERVE,
            None,
        );
        let tight = fits(
            &[Part::Linux, Part::Contracts],
            &pins(),
            22_200_000_000,
            RESERVE,
            None,
        );
        let macos = fits(&[Part::Macos], &pins(), free, 0, None);
        let both = fits(
            &[Part::Contracts, Part::Macos],
            &pins(),
            85_000_000_000,
            0,
            None,
        );
        let host =
            [RESERVE, RESERVE - 1].map(|free| fits(&[Part::Host], &pins(), free, RESERVE, None));

        // then
        assert_eq!((service, linux), (Ok(()), Ok(())));
        assert!(tight.is_err_and(|e| e.contains("at least 12.3 GB")));
        assert!(both.is_err_and(|e| e.contains("at least 85.5 GB")));
        assert!(macos.is_err_and(|e| e.contains("25.5 GB") && e.contains("4.0 GB")));
        assert_eq!(host.map(|fits| fits.is_ok()), [true, false]);
    }

    #[test]
    fn should_ask_for_the_service_by_itself_when_yes_was_given() {
        // given
        let mut shown = Vec::new();

        // when
        let typed = ["y\n", "\n"].map(|text| {
            confirmed_service(true, &mut text.as_bytes(), &mut shown).expect("a terminal")
        });
        let nobody = confirmed_service(false, &mut "y\n".as_bytes(), &mut shown);

        // then
        assert_eq!(typed, [true, false]);
        assert_eq!(shown, b"Install it? [y/N] ".repeat(2));
        assert!(nobody.is_err_and(|e| e.contains("no terminal")));
    }

    #[test]
    fn should_start_only_on_a_yes_when_the_owner_is_asked() {
        // given
        let ask = |text: &str| confirmed(false, true, &mut text.as_bytes(), &mut std::io::sink());

        // when
        let answers = ["y\n", "YES\n", "\n", "", "no\n", "yep\n"].map(ask);
        let unasked = confirmed(true, false, &mut "".as_bytes(), &mut std::io::sink());
        let nobody = confirmed(false, false, &mut "y\n".as_bytes(), &mut std::io::sink());

        // then
        let answers = answers.map(|a| a.expect("read"));
        assert_eq!(answers, [true, true, false, false, false, false]);
        assert_eq!(unasked, Ok(true));
        assert!(nobody.is_err_and(|e| e.contains("--yes")));
    }
}
