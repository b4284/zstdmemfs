//! Mounts the file system, and uses it as programs do.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

const PROGRAM: &str = env!("CARGO_BIN_EXE_zstdmemfs");
const MIB: usize = 1 << 20;

struct Mount {
    process: Child,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Mount {
    /// Returns once the file system says that it is ready, as systemd would have it.
    fn new(args: &[&str]) -> Mount {
        let dir = tempfile::tempdir().unwrap();
        let (root, socket) = (dir.path().join("root"), dir.path().join("notify"));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o750)).unwrap();
        let ready = UnixDatagram::bind(&socket).unwrap();
        ready
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let process = Command::new(PROGRAM)
            .args(["mount", "--foreground"])
            .args(args)
            .arg(&root)
            .env("NOTIFY_SOCKET", &socket)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut message = [0; 16];
        let len = ready.recv(&mut message).expect("it did not mount");
        assert_eq!(&message[..len], b"READY=1");
        Mount {
            process,
            root,
            _dir: dir,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn stat(&self, name: &str) -> i64 {
        let output = Command::new(PROGRAM)
            .args(["stat", "--json"])
            .arg(&self.root)
            .output()
            .unwrap();
        assert!(output.status.success());
        let json = String::from_utf8(output.stdout).unwrap();
        let (_, value) = json.split_once(&format!("\"{name}\": ")).unwrap();
        value[..value.find([',', '}']).unwrap()].parse().unwrap()
    }

    fn signal(&self, signal: &str) {
        let pid = self.process.id().to_string();
        let status = Command::new("kill").args([signal, &pid]).status();
        assert!(status.unwrap().success());
    }

    fn is_mounted(&self) -> bool {
        let root = self.root.to_str().unwrap();
        fs::read_to_string("/proc/self/mounts")
            .unwrap()
            .contains(root)
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if self.process.try_wait().unwrap().is_none() {
            self.signal("-TERM");
            self.process.wait().unwrap();
        }
    }
}

fn eventually(what: &str, mut is_so: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_so() {
        assert!(start.elapsed() < Duration::from_secs(10), "never: {what}");
        sleep(Duration::from_millis(20));
    }
}

/// Lines that differ, so that they compress as a log does.
fn log(bytes: usize) -> Vec<u8> {
    let mut log = Vec::with_capacity(bytes + 100);
    let mut line = 0_u64;
    while log.len() < bytes {
        let id = line.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        writeln!(
            log,
            "2026-12-28 INFO line {line:010} request {id:016x} done"
        )
        .unwrap();
        line += 1;
    }
    log.truncate(bytes);
    log
}

/// Bytes that do not compress.
fn noise(bytes: usize) -> Vec<u8> {
    let mut noise = vec![0; bytes];
    let mut random = File::open("/dev/urandom").unwrap();
    random.read_exact(&mut noise).unwrap();
    noise
}

fn names(dir: &Path) -> Vec<String> {
    let entries = fs::read_dir(dir).unwrap();
    let mut names: Vec<_> = entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn files_read_back_and_take_less_memory() {
    let mount = Mount::new(&[]);
    let log = log(20 * MIB + 12345);
    fs::write(mount.path("a.log"), &log).unwrap();
    assert!(fs::read(mount.path("a.log")).unwrap() == log);

    let mut file = File::open(mount.path("a.log")).unwrap();
    let mut found = [0; 100];
    file.seek(SeekFrom::End(-100)).unwrap();
    file.read_exact(&mut found).unwrap();
    assert_eq!(found, log[log.len() - 100..]);
    file.read_exact_at(&mut found, 12_345_678).unwrap();
    assert_eq!(found, log[12_345_678..][..100]);

    eventually("all is compressed", || {
        mount.stat("uncompressed_blocks") == 0
    });
    assert_eq!(mount.stat("raw_bytes"), log.len() as i64);
    assert_eq!(mount.stat("files"), 1);
    assert!(mount.stat("allocated_bytes") < log.len() as i64 / 2);
    // du(1) sees that too, once the kernel no longer has the attributes from before
    eventually("the file has fewer blocks", || {
        let meta = fs::metadata(mount.path("a.log")).unwrap();
        assert_eq!(meta.len(), log.len() as u64);
        meta.blocks() * 512 < meta.len() / 2
    });
}

#[test]
fn appending_and_truncating() {
    let mount = Mount::new(&["--block-size=4K"]);
    let path = mount.path("a.log");
    let mut expected = Vec::new();
    for i in 0..500 {
        let line = format!("line {i}\n").repeat(i % 7 + 1);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(line.as_bytes()).unwrap();
        expected.extend_from_slice(line.as_bytes());
    }
    assert!(fs::read(&path).unwrap() == expected);

    let file = OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(5000).unwrap();
    file.set_len(10_000).unwrap();
    expected.truncate(5000);
    expected.resize(10_000, 0);
    assert!(fs::read(&path).unwrap() == expected);
}

#[test]
fn names_work_as_in_any_file_system() {
    let mount = Mount::new(&[]);
    let path = |name| mount.path(name);
    assert_eq!(fs::metadata(&mount.root).unwrap().mode() & 0o7777, 0o750);

    fs::create_dir_all(path("a/b")).unwrap();
    fs::write(path("a/b/file"), "one").unwrap();
    assert_eq!(fs::metadata(path("a")).unwrap().nlink(), 3);
    fs::hard_link(path("a/b/file"), path("link")).unwrap();
    symlink("a/b/file", path("symlink")).unwrap();
    assert_eq!(fs::metadata(path("link")).unwrap().nlink(), 2);
    assert_eq!(fs::read_to_string(path("symlink")).unwrap(), "one");
    assert_eq!(names(&mount.root), ["a", "link", "symlink"]);

    // Over a file that is open, which can still be read
    let mut old = File::open(path("link")).unwrap();
    fs::write(path("new"), "two").unwrap();
    fs::rename(path("new"), path("link")).unwrap();
    fs::remove_file(path("a/b/file")).unwrap();
    let mut contents = String::new();
    old.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "one");
    assert_eq!(fs::read_to_string(path("link")).unwrap(), "two");

    let error = fs::remove_dir(path("a")).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::DirectoryNotEmpty);
    fs::rename(path("a/b"), path("b")).unwrap();
    assert_eq!(fs::metadata(path("a")).unwrap().nlink(), 2);
    assert_eq!(names(&path("b/..")), ["a", "b", "link", "symlink"]);

    // More entries than one reply has room for, removed while they are being listed
    fs::create_dir(path("many")).unwrap();
    for i in 0..5000 {
        File::create(path("many").join(format!("a file with number {i}"))).unwrap();
    }
    assert_eq!(names(&path("many")).len(), 5000);
    fs::remove_dir_all(path("many")).unwrap();
    assert_eq!(names(&mount.root), ["a", "b", "link", "symlink"]);
}

#[test]
fn what_the_kernel_keeps_is_not_out_of_date() {
    let mount = Mount::new(&["--ttl=2"]);
    let blocks = |name| fs::metadata(mount.path(name)).unwrap().blocks() as usize * 512;
    // While it is open, the last block is not compressed
    let mut file = File::create(mount.path("log")).unwrap();
    file.write_all(&log(100_000)).unwrap();
    assert!(blocks("log") >= 100_000);
    drop(file);
    eventually("it takes less", || blocks("log") < 50_000);
    assert_eq!(names(&mount.root), ["log"]);

    let look = || {
        (
            names(&mount.root),
            fs::metadata(&mount.root).unwrap().nlink(),
        )
    };
    // Once to have it kept, and once more to see what was
    look();
    let (_, before) = look();
    fs::create_dir(mount.path("dir")).unwrap();
    fs::hard_link(mount.path("log"), mount.path("link")).unwrap();
    for _ in 0..2 {
        assert_eq!(look().0, ["dir", "link", "log"]);
        assert_eq!(look().1, before + 1);
    }
    assert_eq!(fs::metadata(mount.path("log")).unwrap().nlink(), 2);

    // Removed by the file system itself, of which the kernel has to be told
    eventually("the file expires", || names(&mount.root) == ["dir"]);
    assert!(!mount.path("log").exists() && !mount.path("link").exists());
}

#[test]
fn many_can_use_it_at_once() {
    // Large blocks, so that requests come in while others are being answered
    let mount = Mount::new(&["--block-size=1M"]);
    let contents = log(8 * MIB);
    fs::write(mount.path("log"), &contents).unwrap();
    std::thread::scope(|scope| {
        for reader in 0..8_usize {
            let (mount, contents) = (&mount, &contents);
            scope.spawn(move || {
                let mut file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECT)
                    .open(mount.path("log"))
                    .unwrap();
                let mut at = reader * 1_234_567;
                for i in 0..200 {
                    at = (at * 31 + 4099) % (contents.len() - 4096) / 4096 * 4096;
                    // Not through the page cache, so that each read is a request
                    let mut buffer = Aligned([0; 4096]);
                    file.seek(SeekFrom::Start(at as u64)).unwrap();
                    file.read_exact(&mut buffer.0).unwrap();
                    assert!(buffer.0[..] == contents[at..at + 4096], "at {at}");

                    let name = mount.path(&format!("{reader}-{i}"));
                    fs::write(&name, &contents[at..at + i]).unwrap();
                    assert!(fs::read(&name).unwrap() == contents[at..at + i]);
                }
            });
        }
    });
    assert_eq!(names(&mount.root).len(), 1 + 8 * 200);
    assert_eq!(mount.stat("files"), 1 + 8 * 200);
}

/// What can be read into with `O_DIRECT`.
#[repr(align(4096))]
struct Aligned([u8; 4096]);

#[test]
fn a_full_file_system_says_so() {
    let mount = Mount::new(&["--size=4M"]);
    // What counts is the size after compression
    fs::write(mount.path("zeros"), vec![0; 100 * MIB]).unwrap();
    let error = fs::write(mount.path("noise"), noise(8 * MIB)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::StorageFull);
    let written = fs::metadata(mount.path("noise")).unwrap().len() as usize;
    assert!((3 * MIB..=4 * MIB).contains(&written), "{written} bytes");

    fs::remove_file(mount.path("noise")).unwrap();
    eventually("there is room", || {
        fs::write(mount.path("noise"), noise(2 * MIB)).is_ok()
    });
}

#[test]
fn unused_files_expire() {
    let mount = Mount::new(&["--ttl=2"]);
    fs::create_dir(mount.path("dir")).unwrap();
    fs::write(mount.path("dir/unused"), "read by nobody").unwrap();
    fs::hard_link(mount.path("dir/unused"), mount.path("another name")).unwrap();
    fs::write(mount.path("open"), "being read").unwrap();
    fs::write(mount.path("used"), "read now and then").unwrap();
    let mut open = File::open(mount.path("open")).unwrap();

    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        fs::read(mount.path("used")).unwrap();
        if start.elapsed() < Duration::from_millis(1500) {
            assert!(mount.path("dir/unused").exists());
        }
        sleep(Duration::from_millis(50));
    }
    assert_eq!(names(&mount.root), ["dir", "open", "used"]);
    assert_eq!(names(&mount.path("dir")), [""; 0]);
    let error = File::open(mount.path("dir/unused")).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert_eq!(mount.stat("removed_files"), 1);

    // The name can be used again
    fs::write(mount.path("dir/unused"), "a new file").unwrap();
    assert_eq!(
        fs::read_to_string(mount.path("dir/unused")).unwrap(),
        "a new file"
    );

    // The time starts once a file is closed
    let mut contents = String::new();
    open.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "being read");
    drop(open);
    sleep(Duration::from_secs(1));
    assert!(mount.path("open").exists());
    eventually("the closed file expires", || !mount.path("open").exists());
}

#[test]
fn files_can_have_a_ttl_of_their_own() {
    let mount = Mount::new(&["--ttl=3"]);
    let ttl = |args: &[&str]| {
        let output = Command::new(PROGRAM)
            .current_dir(&mount.root)
            .arg("ttl")
            .args(args)
            .output()
            .unwrap();
        let text = [output.stdout, output.stderr].concat();
        (output.status.success(), String::from_utf8(text).unwrap())
    };
    let set = |args: &[&str]| assert_eq!(ttl(args), (true, String::new()));
    for name in ["default", "long", "never", "open", "reset", "short"] {
        fs::write(mount.path(name), name).unwrap();
    }
    fs::create_dir(mount.path("dir")).unwrap();
    symlink("long", mount.path("link")).unwrap();

    set(&["--set=1", "short", "open"]);
    set(&["--set=1h", "link"]);
    set(&["--set=never", "never", "reset"]);
    let open = File::open(mount.path("open")).unwrap();
    let shown = "short: 1s\nlong: 1h\nnever: never\ndefault: 3s (default)\n";
    assert_eq!(
        ttl(&["short", "long", "never", "default"]),
        (true, shown.into())
    );
    assert_eq!(mount.stat("own_ttl_files"), 5);
    let (ok, message) = ttl(&["dir", "nowhere", "never"]);
    assert!(!ok && message.starts_with("never: never\n"), "{message}");
    assert!(message.contains("dir: not a regular file\n"), "{message}");
    assert!(message.contains("nowhere: No such file"), "{message}");

    // Looking at it is not using the file
    eventually("the short one expires", || {
        ttl(&["short"]);
        !mount.path("short").exists()
    });
    assert_eq!(names(&mount.root).len(), 7);
    eventually("the default one expires", || {
        !mount.path("default").exists()
    });
    // Renamed, and written to again
    fs::rename(mount.path("never"), mount.path("renamed")).unwrap();
    fs::write(mount.path("renamed"), "something else").unwrap();
    assert_eq!(ttl(&["renamed"]).1, "renamed: never\n");
    assert_eq!(
        names(&mount.root),
        ["dir", "link", "long", "open", "renamed", "reset"]
    );

    set(&["--set=default", "reset"]);
    drop(open);
    eventually("the closed one expires", || !mount.path("open").exists());
    assert!(mount.path("reset").exists());
    eventually("the one reset expires", || !mount.path("reset").exists());
    assert_eq!(names(&mount.root), ["dir", "link", "long", "renamed"]);
}

#[test]
fn files_can_have_a_ttl_where_others_have_none() {
    let mount = Mount::new(&[]);
    fs::write(mount.path("kept"), "for good").unwrap();
    fs::write(mount.path("removed"), "soon").unwrap();
    let output = Command::new(PROGRAM)
        .args(["ttl", "--set=1"])
        .arg(mount.path("removed"))
        .output()
        .unwrap();
    assert!(output.status.success());
    eventually("it expires", || !mount.path("removed").exists());
    assert!(mount.path("kept").exists());
}

#[test]
fn retention_removes_what_was_not_used_for_longest() {
    let mount = Mount::new(&["--size=16M", "--retention=10M"]);
    let write = |name| fs::write(mount.path(name), noise(3 * MIB)).unwrap();
    for name in ["a", "b", "c"] {
        write(name);
    }
    sleep(Duration::from_millis(300));
    assert_eq!(names(&mount.root), ["a", "b", "c"]);

    // Now "b" is the one not used for longest, and "c" comes after
    fs::read(mount.path("a")).unwrap();
    write("d");
    eventually("one file is removed", || names(&mount.root).len() == 3);
    assert_eq!(names(&mount.root), ["a", "c", "d"]);

    // What is open stays, whatever it takes
    let open = File::open(mount.path("c")).unwrap();
    write("e");
    eventually("another is removed", || names(&mount.root).len() == 3);
    assert_eq!(names(&mount.root), ["c", "d", "e"]);

    // One file that takes more than is to be kept, which only fits if the others go
    fs::write(mount.path("large"), noise(12 * MIB)).unwrap();
    eventually("the others are removed", || names(&mount.root).len() == 2);
    sleep(Duration::from_millis(300));
    assert_eq!(names(&mount.root), ["c", "large"]);
    // Closing a file is a use of it, which leaves the large one unused for longest
    drop(open);
    eventually("only the last is left", || names(&mount.root) == ["c"]);
    assert_eq!(mount.stat("removed_files"), 5);
}

#[test]
fn memory_goes_back_to_the_system() {
    let mount = Mount::new(&[]);
    for i in 0..4 {
        fs::write(mount.path(&format!("{i}")), noise(50 * MIB)).unwrap();
    }
    assert!(mount.stat("resident_bytes") > 200 * MIB as i64);
    for i in 0..4 {
        fs::remove_file(mount.path(&format!("{i}"))).unwrap();
    }
    eventually("little is left", || {
        mount.stat("resident_bytes") < 50 * MIB as i64
    });
}

#[test]
fn only_compression_has_the_priority_asked_for() {
    let mount = Mount::new(&["--threads=3", "--nice=15", "--ionice=idle"]);
    let mut niced = 0;
    for task in fs::read_dir(format!("/proc/{}/task", mount.process.id())).unwrap() {
        let stat = fs::read_to_string(task.unwrap().path().join("stat")).unwrap();
        let (name, fields) = stat.rsplit_once(") ").unwrap();
        let nice: i32 = fields.split(' ').nth(16).unwrap().parse().unwrap();
        let compresses = name.contains("(compress-");
        assert_eq!(nice, if compresses { 15 } else { 0 }, "{name}");
        niced += i32::from(compresses);
    }
    assert_eq!(niced, 3);
    assert_eq!((mount.stat("nice"), mount.stat("threads")), (15, 3));
    assert_eq!(mount.stat("ionice"), 3 << 13);
    // It works nonetheless
    fs::write(mount.path("a.log"), log(MIB)).unwrap();
    eventually("all is compressed", || mount.stat("compressed_blocks") == 8);
}

#[test]
fn a_signal_unmounts_even_if_files_are_open() {
    let mut mount = Mount::new(&[]);
    assert!(mount.is_mounted());
    mount.signal("-INT");
    assert!(mount.process.wait().unwrap().success());
    assert!(!mount.is_mounted());

    let mut mount = Mount::new(&[]);
    let _open = File::create(mount.path("open")).unwrap();
    mount.signal("-TERM");
    assert!(mount.process.wait().unwrap().success());
    assert!(!mount.is_mounted());
}

/// The processes that have `argument` among those that they were started with.
fn processes_with(argument: &str) -> Vec<String> {
    let processes = fs::read_dir("/proc").unwrap();
    processes
        .map(|entry| entry.unwrap().path())
        .filter(|process| {
            let command = fs::read(process.join("cmdline")).unwrap_or_default();
            let mut arguments = command.split(|&byte| byte == 0);
            arguments.any(|found| found == argument.as_bytes())
        })
        .map(|process| process.file_name().unwrap().to_str().unwrap().to_owned())
        .collect()
}

#[test]
fn it_stays_in_the_background_once_mounted() {
    let dir = tempfile::tempdir().unwrap();
    let mountpoint = dir.path().file_name().unwrap().to_str().unwrap();
    // This returns once nobody has standard output and error open any more
    let output = Command::new(PROGRAM)
        .args(["mount", mountpoint])
        .current_dir(dir.path().parent().unwrap())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!((output.stdout, output.stderr), (vec![], vec![]));

    let [daemon] = &processes_with(mountpoint)[..] else {
        panic!("not one process: {:?}", processes_with(mountpoint));
    };
    let on_disk = fs::metadata(dir.path().parent().unwrap()).unwrap().dev();
    assert_ne!(fs::metadata(dir.path()).unwrap().dev(), on_disk);
    fs::write(dir.path().join("log"), log(MIB)).unwrap();
    assert_eq!(fs::read(dir.path().join("log")).unwrap(), log(MIB));

    let process = Path::new("/proc").join(daemon);
    assert_eq!(fs::read_link(process.join("cwd")).unwrap(), Path::new("/"));
    let stat = fs::read_to_string(process.join("stat")).unwrap();
    let session = stat.rsplit(") ").next().unwrap().split(' ').nth(3);
    assert_eq!(session, Some(daemon.as_str()));

    let killed = Command::new("kill").arg(daemon).status().unwrap();
    assert!(killed.success());
    eventually("it ends", || processes_with(mountpoint).is_empty());
    assert_eq!(fs::metadata(dir.path()).unwrap().dev(), on_disk);
}

#[test]
fn it_fails_if_it_cannot_start_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let mountpoint = dir.path().to_str().unwrap();
    // That is too few for all that it opens
    let output = Command::new("sh")
        .args(["-c", "ulimit -n 6 && exec \"$@\"", "sh", PROGRAM])
        .args(["mount", mountpoint])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.starts_with("zstdmemfs: "), "{message:?}");
    assert!(message.contains("Too many open files"), "{message:?}");
    assert!(processes_with(mountpoint).is_empty());
}

#[test]
fn mistakes_are_explained() {
    let run = |args: &[&str]| {
        let output = Command::new(PROGRAM).args(args).output().unwrap();
        assert!(!output.status.success(), "{args:?} succeeds");
        String::from_utf8(output.stderr).unwrap()
    };
    assert!(run(&["mount", "/nowhere"]).contains("/nowhere: No such file"));
    assert!(run(&["mount", "/etc/passwd"]).contains("not a directory"));
    assert!(run(&["mount", "/tmp", "--fast=1", "--level=3"]).contains("cannot be used with"));
    let larger = run(&["mount", "/tmp", "--size=1G", "--retention=2G"]);
    assert!(larger.contains("--retention is larger than --size"));
    assert!(run(&["stat", "/tmp"]).contains("not on a zstdmemfs"));
}
