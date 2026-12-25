//! The part `service` against a `launchctl` and a `mayfly` that are scripts: they keep the jobs that
//! are loaded, and the files a service has, in the test's folder.

use super::super::service::LABEL;
use super::*;

/// The files of a service, below the home folder.
const FILES: [&str; 6] = [
    "Library/LaunchAgents/io.github.pzmi.mayfly.plist",
    "Library/Application Support/mayfly/service.json",
    "Library/Application Support/mayfly/places.json",
    "Library/Logs/mayfly/mayflyd.log",
    "Library/Application Support/mayfly/places.lock",
    "Library/Application Support/mayfly/places.mayfly-new",
];

const LAUNCHCTL: &str = r#"label=${2##*/}
end() { [ ! -e "$ROOT/pid-$1" ] || {
  pid=$(cat "$ROOT/pid-$1")
  # its group, or itself when it has none yet
  kill -9 "-$pid" 2>/dev/null || kill -9 "$pid"
  rm "$ROOT/pid-$1"
}; }
case "$1" in
print) [ ! -e "$ROOT/mute" ] || { echo 'mute' >&2; exit 1; }
  [ -e "$ROOT/job-$label" ] || { echo 'Could not find service' >&2; exit 113; }
  cat "$ROOT/job-$label"
  [ -e "$ROOT/down" ] || [ -e "$ROOT/no-pid" ] || printf '\tpid = 4711\n' ;;
bootstrap) label=$(sed -n 's|^<key>Label</key><string>\(.*\)</string>$|\1|p' "$3")
  home=$(sed -n 's|^<key>TART_HOME</key><string>\(.*\)</string>$|\1|p' "$3")
  job=$(sed -n 's|^<string>\(.*\)</string></array>$|\1|p' "$3")
  cp "$3" "$ROOT/job-$label"
  TART_HOME="$home" setsid /bin/sh "$job" > /dev/null 2>&1 < /dev/null &
  echo $! > "$ROOT/pid-$label"
  [ ! -e "$ROOT/forgets" ] || rm "$ROOT/job-$label" ;;
bootout) [ ! -e "$ROOT/holds" ] || { echo 'Boot-out failed: 5: Input/output error' >&2; exit 5; }
  # what is left in the job's process group
  end "$label"
  rm "$ROOT/job-$label" || exit 3 ;;
kill) : > "$ROOT/down" ;;
kickstart) rm "$ROOT/down" ;;
end) end "$label" ;;
esac"#;

const MAYFLY: &str = r#"job="$ROOT/job-io.github.pzmi.mayfly"
plist="$HOME/Library/LaunchAgents/io.github.pzmi.mayfly.plist"
notes="$HOME/Library/Application Support/mayfly"
svc=$(cd "$(dirname "$0")/.." && pwd)
case "$*" in
*" service install")
  mkdir -p "$HOME/Library/LaunchAgents" "$notes" "$HOME/Library/Logs/mayfly" || exit 1
  [ -f "$svc/libexec/mayfly/guest/linux-arm64/launcher" ] && [ -x "$svc/bin/mayflyd" ] || exit 1
  echo "<string>$svc/config.toml</string>" | tee "$plist" > "$job"
  echo "{\"config\": \"$svc/config.toml\"}" > "$notes/service.json"
  echo "{\"places\": [{\"state_dir\": \"$svc/s\"}]}" > "$notes/places.json"
  : > "$notes/places.lock"
  said='mayflyd: cannot serve metrics on the `[metrics] listen` address: Address already in use'
  printf '%s\n%s\n' "$said" "$said" > "$HOME/Library/Logs/mayfly/mayflyd.log" ;;
*" status") [ -e "$job" ] && [ ! -e "$ROOT/down" ] ;;
"service uninstall") rm "$plist" "$notes/service.json" && rm -f "$job" ;;
vm-shim*) shift
  while [ $# -gt 1 ]; do
    case "$1" in --vm) vm=$2 ;; --dir) dir=$2 ;; esac
    shift 2
  done
  leave=setsid
  [ ! -e "$ROOT/stays" ] || leave=
  exec $leave /bin/sh -c '"$1" run --no-graphics "$2"; echo {} > "$3/exit.json"' \
    sh "$ROOT/bin/tart" "$vm" "$dir" ;;
*) exit 64 ;;
esac"#;

/// What a test puts into a [`Mac`] first.
type Given = Box<dyn Fn(&Mac)>;

/// A world with a user's home folder, launchd and mayfly.
struct Mac {
    world: World,
    home: PathBuf,
}

/// Ends the processes of the jobs that a test left with launchd, or that launchd forgot.
impl Drop for Mac {
    fn drop(&mut self) {
        let left = std::fs::read_dir(&self.world.root).into_iter().flatten();
        for entry in left.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(label) = name.strip_prefix("pid-") {
                let _ = std::process::Command::new(self.world.root.join("bin/launchctl"))
                    .args(["end", label])
                    .status();
            }
        }
    }
}

impl Mac {
    fn new() -> Self {
        let world = World::new();
        let home = world.root.join("owner");
        for folder in ["Library/Application Support", "Library/Logs"] {
            std::fs::create_dir_all(home.join(folder)).expect("a home folder");
        }
        let scripts = [
            ("launchctl", LAUNCHCTL),
            ("mayfly", MAYFLY),
            ("mayflyd", "exit 1"),
        ];
        for (name, body) in scripts {
            let root = world.root.display();
            let text =
                format!("#!/bin/sh\nROOT='{root}'\necho \"$0 $*\" >> \"$ROOT/calls\"\n{body}\n");
            script(&world.root.join("bin").join(name), &text);
        }
        Self { world, home }
    }

    fn env(&self, interrupt_at: Option<&'static str>) -> Env {
        let identity = Identity {
            home: Some(self.home.display().to_string()),
            ..Identity::default()
        };
        let mut env = self.world.env("", identity, interrupt_at);
        env.user_env
            .push(("HOME".into(), self.home.clone().into_os_string()));
        env
    }

    fn put(&self, file: &str, held: &str) {
        let path = self.home.join(file);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("mkdir");
        std::fs::write(path, held).expect("a file");
    }

    fn load(&self, held: &str) {
        std::fs::write(self.world.root.join(format!("job-{LABEL}")), held).expect("a job");
    }

    /// The jobs launchd holds.
    fn jobs(&self) -> Vec<String> {
        std::fs::read_dir(&self.world.root)
            .expect("the root")
            .map(|entry| entry.expect("an entry").file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| name.starts_with("job-"))
            .collect()
    }

    /// The files and folders of a service that are there.
    fn there(&self) -> Vec<String> {
        let folders = [
            "Library/LaunchAgents",
            "Library/Application Support/mayfly",
            "Library/Logs/mayfly",
        ];
        FILES
            .iter()
            .chain(&folders)
            .filter(|path| self.home.join(path).exists())
            .map(|path| (*path).to_owned())
            .collect()
    }

    /// A run that crashed with its service installed, and its folder.
    fn crashed(&self) -> PathBuf {
        let run_dir = crashed(&self.world, None);
        let made = [
            "Library/LaunchAgents",
            "Library/Application Support/mayfly",
            "Library/Logs/mayfly",
        ]
        .map(|folder| self.home.join(folder).display().to_string())
        .to_vec();
        let line = serde_json::to_string(&Entry::Service { made }).expect("a line") + "\n";
        std::fs::write(run_dir.join("record.jsonl"), line).expect("record");
        let config = format!("{}/svc/config.toml", run_dir.display());
        self.put(FILES[0], &format!("<string>{config}</string>"));
        self.put(FILES[1], &format!("{{\"config\": \"{config}\"}}"));
        let state = format!("{}/svc/s", run_dir.display());
        let places = format!("{{\"places\": [{{\"state_dir\": \"{state}\"}}]}}");
        self.put(FILES[2], &places);
        self.put(FILES[3], "mayflyd: a taken port\n");
        self.put(FILES[4], "");
        self.put(FILES[5], &places);
        self.load(&config);
        run_dir
    }
}

#[test]
fn should_leave_nothing_of_the_service_when_the_part_ran() {
    // given
    let mac = Mac::new();
    let env = mac.env(None);

    // when
    let outcome = execute(&env, &mac.world.only(&[Part::Service]));

    // then
    for id in [
        "service-install",
        "service-retries",
        "service-stays-stopped",
        "service-uninstall",
        "vm-outlives-bootout",
    ] {
        let said = evidence(&outcome.report, id);
        assert_eq!(status(&outcome.report, id).0, "pass", "{id}: {said}");
    }
    assert_eq!(
        status(&outcome.report, "launchd-service-mode"),
        (
            "not_run".to_owned(),
            "needs --service-user <user>".to_owned()
        )
    );
    assert_eq!(mac.jobs(), Vec::<String>::new());
    assert_eq!(mac.there(), Vec::<String>::new());
    let said = mac.world.said.borrow();
    assert!(
        said[0].starts_with(
            "to undo this part by hand, unless you installed mayfly since: `launchctl bootout gui/"
        ) && said[0].contains(LABEL)
            && FILES.iter().all(|file| said[0].contains(file)),
        "{said:?}"
    );
    assert!(
        !said.iter().any(|text| text.starts_with("sudo")),
        "{said:?}"
    );
    let report = outcome.report.to_string();
    assert!(
        !report.contains(&mac.world.root.display().to_string()),
        "{report}"
    );
    drop(said);
    mac.world.assert_clean();
}

#[test]
fn should_not_say_that_it_stays_stopped_when_it_was_not_seen_to_run() {
    // given: a launchd that never names the process of the job
    let mac = Mac::new();
    let env = mac.env(None);
    std::fs::write(mac.world.root.join("no-pid"), "").expect("a mark");

    // when
    let outcome = execute(&env, &mac.world.only(&[Part::Service]));

    // then
    let said = evidence(&outcome.report, "service-stays-stopped");
    assert_eq!(status(&outcome.report, "service-stays-stopped").0, "fail");
    assert_eq!(said[0]["stayed_down"], true, "{said:#}");
    assert_eq!(said[0]["before"]["launchd_named_its_process"], false);
    assert_eq!(status(&outcome.report, "service-uninstall").0, "pass");
    mac.world.assert_clean();
}

#[test]
fn should_not_pass_when_the_job_was_not_loaded_before_it_was_unloaded() {
    // given: a launchd that lost both jobs before they were to be unloaded
    let mac = Mac::new();
    let mut env = mac.env(None);
    let root = mac.world.root.clone();
    std::fs::write(root.join("forgets"), "").expect("a mark");
    at_steps(&mut env, move |step, _| {
        if step == "service-uninstall" {
            std::fs::remove_file(root.join(format!("job-{LABEL}"))).expect("the job goes");
        }
    });

    // when
    let outcome = execute(&env, &mac.world.only(&[Part::Service]));

    // then
    for (id, before) in [
        ("service-uninstall", "/before/launchd"),
        ("vm-outlives-bootout", "/launchd_before"),
    ] {
        let said = &evidence(&outcome.report, id)[0];
        assert_eq!(status(&outcome.report, id).0, "fail", "{id}: {said:#}");
        assert_eq!(
            said.pointer(before).and_then(serde_json::Value::as_str),
            Some("holds no such job"),
            "{id}: {said:#}"
        );
    }
    mac.world.assert_clean();
}

#[test]
fn should_not_say_that_a_vm_goes_on_when_its_shim_stayed_in_the_jobs_process_group() {
    // given
    let mac = Mac::new();
    let env = mac.env(None);
    std::fs::write(mac.world.root.join("stays"), "").expect("a mark");

    // when
    let outcome = execute(&env, &mac.world.only(&[Part::Service]));

    // then
    let said = &evidence(&outcome.report, "vm-outlives-bootout")[0];
    assert_eq!(status(&outcome.report, "vm-outlives-bootout").0, "fail");
    assert_eq!(said["launchd_before"], "holds the job", "{said:#}");
    assert_eq!(said["unloaded"], true, "{said:#}");
    assert_eq!(said["runs_seconds_later"]["runs"], false, "{said:#}");
    // nor is a shim waited for that ended with it
    assert_eq!(
        said["shim_noted_the_end_after_tart_stop"],
        serde_json::Value::Null,
        "{said:#}"
    );
    mac.world.assert_clean();
}

#[test]
fn should_leave_no_job_loaded_when_the_part_is_interrupted() {
    for step in [
        "service-installs",
        "service-retries",
        "service-stays-stopped",
        "service-uninstall",
    ] {
        // given
        let mac = Mac::new();
        let env = mac.env(Some(step));

        // when
        let outcome = execute(&env, &mac.world.only(&[Part::Service]));

        // then
        assert_eq!(outcome.code, 130, "{step}");
        assert_eq!(mac.jobs(), Vec::<String>::new(), "{step}");
        assert_eq!(mac.there(), Vec::<String>::new(), "{step}");
        mac.world.assert_clean();
    }
}

#[test]
fn should_refuse_the_service_when_anything_of_a_real_one_is_there() {
    let file = |at: usize| move |mac: &Mac| mac.put(FILES[at], "somebody's");
    let cases: [(&str, Given); 8] = [
        ("mayfly.plist is there", Box::new(file(0))),
        ("service.json is there", Box::new(file(1))),
        ("places.json is there", Box::new(file(2))),
        ("mayflyd.log is there", Box::new(file(3))),
        ("places.lock is there", Box::new(file(4))),
        ("places.mayfly-new is there", Box::new(file(5))),
        (
            "launchd holds a job named",
            Box::new(|mac| mac.load("somebody's")),
        ),
        (
            "whether launchd holds one is not known",
            Box::new(|mac| std::fs::write(mac.world.root.join("mute"), "").expect("a mark")),
        ),
    ];
    for (why, given) in cases {
        // given
        let mac = Mac::new();
        given(&mac);
        let env = mac.env(None);
        let before = (mac.jobs(), mac.there());
        let page = Page::of(&env);

        // when
        let outcome = execute(&env, &mac.world.only(&[Part::Service]));

        // then: before anything is made
        assert_eq!(outcome.code, 2);
        assert!(page.text().contains(why), "{}", page.text());
        assert_eq!((mac.jobs(), mac.there()), before);
        mac.world.assert_clean();
    }
}

#[test]
fn should_unload_and_delete_the_service_when_a_crashed_run_is_cleaned_up() {
    // given
    let mac = Mac::new();
    let env = mac.env(None);
    mac.crashed();

    // when
    let code = super::super::clean_up(&env, None);

    // then
    assert_eq!(code, 0);
    assert_eq!(mac.jobs(), Vec::<String>::new());
    assert_eq!(mac.there(), Vec::<String>::new());
    mac.world.assert_clean();
}

#[test]
fn should_leave_a_service_alone_when_somebody_installed_one_after_a_crash() {
    // given: the run's was undone by hand, and mayfly installed for good
    let mac = Mac::new();
    let env = mac.env(None);
    mac.crashed();
    for file in FILES {
        mac.put(file, "somebody's");
    }
    mac.load("somebody's");
    let before = (mac.jobs(), mac.there());

    // when
    let code = super::super::clean_up(&env, None);

    // then: nothing of the run is left, and nothing of theirs was touched
    assert_eq!(code, 0);
    assert_eq!((mac.jobs(), mac.there()), before);
    let calls = std::fs::read_to_string(mac.world.root.join("calls")).expect("calls");
    assert!(!calls.contains("bootout"), "{calls}");
    mac.world.assert_clean();
}

#[test]
fn should_keep_the_folder_and_say_how_when_launchd_does_not_let_the_job_go() {
    // given
    let mac = Mac::new();
    let env = mac.env(None);
    let run_dir = mac.crashed();
    let holds = mac.world.root.join("holds");
    std::fs::write(&holds, "").expect("a mark");
    let page = Page::of(&env);

    // when
    let code = super::super::clean_up(&env, None);
    let (there, text) = (run_dir.is_dir(), page.text());
    std::fs::remove_file(&holds).expect("it lets go");
    let again = super::super::clean_up(&env, None);

    // then: its program is in that folder
    assert_eq!(code, 1);
    assert!(there);
    assert!(text.contains("Input/output error"), "{text}");
    assert!(
        text.contains("unload it: `launchctl bootout gui/") && text.contains(LABEL),
        "{text}"
    );
    assert!(
        !mac.home.join(FILES[0]).exists(),
        "not loaded at the next login"
    );
    assert_eq!((again, mac.jobs()), (0, Vec::new()));
    mac.world.assert_clean();
}

#[test]
fn should_say_how_to_undo_the_service_when_a_run_cannot_be_replayed() {
    // given
    let mac = Mac::new();
    let env = mac.env(None);
    let run_dir = mac.crashed();
    std::fs::remove_file(run_dir.join("record.jsonl")).expect("the record goes");
    let page = Page::of(&env);

    // when
    let code = super::super::clean_up(&env, None);

    // then
    assert_eq!(code, 2);
    let text = page.text();
    let unload = text.find(". unload its job: `launchctl bootout gui/");
    let delete = text.find(". delete its service's files: `rm '");
    let folder = text.find(". delete the folder '");
    assert!(
        unload.is_some() && unload < delete && delete < folder,
        "{text}"
    );
    assert_eq!(mac.jobs().len(), 1, "nothing was done");
}

#[test]
fn should_remove_the_service_when_the_runs_folder_is_gone() {
    for named in [false, true] {
        // given: macOS cleared the temporary directory after a crash
        let mac = Mac::new();
        let mut env = mac.env(None);
        env.ps = ps(&mac.world, "/sbin/launchd");
        let run_dir = mac.crashed();
        let label = super::super::service::vm_label("0a1b2c3d");
        let vm_job = mac.world.root.join(format!("job-{label}"));
        std::fs::write(vm_job, format!("{}/svc/vm.sh", run_dir.display())).expect("a job");
        std::fs::remove_dir_all(&run_dir).expect("the folder goes");
        let page = Page::of(&env);

        // when
        let next = execute(&env, &mac.world.only(&[Part::Host]));
        let refused = page.text();
        let code = super::super::clean_up(&env, named.then_some(run_dir.as_path()));
        let cleaned = page.text();
        let again = super::super::clean_up(&env, Some(&run_dir));

        // then: a run in between would have written over the note of it
        assert_eq!(next.code, 2);
        assert!(refused.contains("hw01 --cleanup"), "{refused}");
        assert_eq!((code, again), (0, 0), "{cleaned}");
        assert!(!cleaned.contains("nothing to clean up"), "{cleaned}");
        assert!(page.text().contains("nothing to clean up"));
        assert_eq!(mac.jobs(), Vec::<String>::new());
        let files = FILES.iter().filter(|file| mac.home.join(file).exists());
        assert_eq!(files.count(), 0);
        assert!(!env.last.exists());
        mac.world.assert_clean();
    }
}

#[test]
fn should_leave_somebody_elses_service_alone_when_the_runs_folder_is_gone() {
    // given: a service, and then only what one leaves when it is uninstalled
    for (files, job) in [(&FILES[..], true), (&FILES[3..5], false)] {
        let mac = Mac::new();
        let mut env = mac.env(None);
        env.ps = ps(&mac.world, "/sbin/launchd");
        let run_dir = crashed(&mac.world, None);
        std::fs::remove_dir_all(&run_dir).expect("the folder goes");
        for file in files {
            mac.put(file, "somebody's");
        }
        if job {
            mac.load("somebody's");
        }
        let before = (mac.jobs(), mac.there());
        let page = Page::of(&env);

        // when
        let code = super::super::clean_up(&env, None);

        // then
        assert_eq!(code, 0, "{}", page.text());
        assert_eq!((mac.jobs(), mac.there()), before);
        assert!(page.text().contains("it was left alone"), "{}", page.text());
        let calls = std::fs::read_to_string(mac.world.root.join("calls")).expect("calls");
        assert!(!calls.contains("bootout"), "{calls}");
        mac.world.assert_clean();
    }
}

#[test]
fn should_name_what_else_a_run_left_when_its_folder_is_gone() {
    // given: a VM of the run that goes on, and its keychain in the user's list
    let mac = Mac::new();
    let mut env = mac.env(None);
    env.ps = ps(&mac.world, "tart run --no-graphics hw01-0a1b2c3d-guest");
    let run_dir = crashed(&mac.world, None);
    std::fs::remove_dir_all(&run_dir).expect("the folder goes");
    let security = mac.world.root.join("bin/security");
    let keychain = run_dir.join("hw01.keychain-db");
    script(
        &security,
        &format!("#!/bin/sh\necho '    \"{}\"'\n", keychain.display()),
    );
    env.security = Some(security);
    let page = Page::of(&env);

    // when
    let code = super::super::clean_up(&env, None);

    // then: said, not done, and asked for again
    let text = page.text();
    assert_eq!(code, 1, "{text}");
    assert!(
        text.contains("process 4711 bears the run's name and runs: tart run"),
        "{text}"
    );
    assert!(
        text.contains("your keychain search list still names"),
        "{text}"
    );
    assert!(text.contains("NOT everything"), "{text}");
    assert!(env.last.exists());
    let way_out = format!(
        "If none of that is the run's, delete '{}', and a new part starts",
        env.last.display()
    );
    assert!(text.contains(&way_out), "{text}");
    std::fs::remove_file(&env.last).expect("as it says");
    assert!(super::super::prepare(&env, &mac.world.only(&[Part::Host])).is_ok());
}

#[test]
fn should_not_say_to_delete_the_list_of_places_when_it_names_another_too() {
    // given: a service somebody installed since, whose list still names the run's place
    let mac = Mac::new();
    let mut env = mac.env(None);
    env.ps = ps(&mac.world, "/sbin/launchd");
    let run_dir = crashed(&mac.world, None);
    let places = format!(
        "{{\"places\": [{{\"state_dir\": \"{}/svc/s\"}}, {{\"state_dir\": \"/theirs\"}}]}}",
        run_dir.display()
    );
    mac.put(FILES[2], &places);
    let page = Page::of(&env);

    // when: with the folder and no record in it, and then without the folder
    let by_hand = super::super::clean_up(&env, None);
    let steps = page.text();
    std::fs::remove_dir_all(&run_dir).expect("the folder goes");
    let code = super::super::clean_up(&env, None);

    // then
    let text = page.text();
    assert_eq!((by_hand, code), (2, 0), "{text}");
    assert!(steps.contains("delete the folder"), "{steps}");
    assert!(!steps.contains("delete its service's files"), "{steps}");
    assert!(text.contains("is not this run's"), "{text}");
    assert!(text.contains("nothing to clean up"), "{text}");
    assert!(!text.contains("the service it had installed"), "{text}");
    assert!(mac.home.join(FILES[2]).exists());
    mac.world.assert_clean();
}

#[test]
fn should_remove_a_list_of_places_that_was_cut_off_when_a_crashed_run_is_cleaned_up() {
    // given
    let mac = Mac::new();
    let env = mac.env(None);
    let run_dir = mac.crashed();
    let half = format!(
        "{{\"places\": [{{\"state_dir\": \"{}/svc/s",
        run_dir.display()
    );
    mac.put(FILES[5], &(half + "/"));

    // when
    let code = super::super::clean_up(&env, None);

    // then
    assert_eq!(code, 0);
    assert_eq!(mac.there(), Vec::<String>::new());
    mac.world.assert_clean();
}

#[test]
fn should_name_the_cleanup_when_the_service_that_is_there_is_a_crashed_runs() {
    // given
    let mac = Mac::new();
    let env = mac.env(None);
    mac.crashed();
    let page = Page::of(&env);

    // when
    let outcome = execute(&env, &mac.world.only(&[Part::Service]));

    // then: not that the user has a service of their own
    let text = page.text();
    assert_eq!(outcome.code, 2);
    assert!(text.contains("`cargo xtask hw01 --cleanup`"), "{text}");
    assert!(!text.contains("this user has one"), "{text}");
}

#[test]
fn should_refuse_the_service_when_its_sockets_path_would_be_too_long() {
    for keep_downloads in [false, true] {
        // given
        let mac = Mac::new();
        let mut env = mac.env(None);
        let long = mac.world.root.join("x".repeat(103));
        std::fs::create_dir(&long).expect("mkdir");
        env.temp_parent = long.clone();
        env.keep_parent = long.join("mayfly-hw01-images");
        let page = Page::of(&env);
        let options = Options {
            keep_downloads,
            ..mac.world.only(&[Part::Service])
        };

        // when
        let outcome = execute(&env, &options);

        // then: before anything is made, with the way out
        let text = page.text();
        let way_out = if keep_downloads {
            "Run the part without `--keep-downloads`"
        } else {
            "Add `--keep-downloads`"
        };
        assert_eq!(outcome.code, 2);
        assert!(text.contains("macOS takes 103"), "{text}");
        assert!(text.contains(way_out), "{text}");
        assert_eq!(mac.there(), Vec::<String>::new());
        assert_eq!(std::fs::read_dir(&long).expect("it").count(), 0);
    }
}
