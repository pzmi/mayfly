# Runbook

What an operator does when mayfly refuses or reports something. OPS-04 writes the rest (see its
card); until then this file holds the entries of the tasks that needed one.

## `mayflyd` refuses its configuration or an image manifest

<!-- Pinned by:
  the refusal in each role, its line and exit 78:
    crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_when_the_config_is_writable_in_the_all_role
    and should_refuse_to_start_when_a_manifest_is_writable_in_the_all_role
    (each with `_control_role` and `_data_role`)
    crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_when_a_third_user_owns_the_config
    and should_refuse_to_start_when_a_third_user_owns_a_manifest
  every pool's problem, named by its pool:
    crates/mayfly-composition/tests/manifest.rs::should_name_each_mismatch_when_a_manifest_disagrees_with_the_deployment
    crates/mayfly-cli/tests/operator.rs::should_name_the_second_pool_when_only_its_manifest_is_writable
  doctor's lines and exit 1:
    crates/mayfly-cli/tests/operator.rs::should_fail_doctor_when_the_config_is_writable
    and should_fail_doctor_when_a_pool_manifest_is_writable
    crates/mayfly-composition/src/operator/doctor.rs tests::should_say_only_what_it_can_when_the_owner_is_another_user
  the folder warning:
    crates/mayfly-cli/tests/operator.rs::should_warn_in_doctor_when_others_can_write_a_folder_above
    and should_say_the_manifests_folders_were_not_checked_when_the_config_does_not_load
    crates/mayfly-composition/src/trusted_file.rs tests::should_tell_the_owner_from_the_mode_when_a_folder_is_unsafe
  what is not a regular file:
    crates/mayfly-composition/tests/config.rs::should_suggest_no_command_when_the_config_is_not_a_regular_file
  the symlink:
    crates/mayfly-composition/tests/manifest.rs::should_judge_the_target_when_the_manifest_is_a_symlink
  the path quoted in the command:
    crates/mayfly-composition/src/trusted_file.rs tests::should_give_the_quoted_command_when_a_file_is_at_fault
  What is marked a limitation has no test.
-->

**What you see.** `mayflyd`, in any role, exits 78 and prints a line like one of these:

```text
config: /etc/mayfly/config.toml is writable by group or others (mode 0664): whoever can write it chooses what mayfly runs (fix: chmod go-w '/etc/mayfly/config.toml')
pools[0].image_manifest: /etc/mayfly/images/mac.toml is owned by uid 502, neither root nor uid 501, the user mayfly runs as: its owner can change it, and whoever can write it chooses the runner (fix: sudo chown 501 '/etc/mayfly/images/mac.toml')
```

A path that is not a regular file (a directory, say) exits 78 too, with no command to run:

```text
cannot read configuration /tmp: not a regular file
```

`mayfly doctor --config <config>`, run as the user `mayflyd` runs as, shows the same line in its
`config` or `image_manifests` check and exits 1. Run as another user it says whom it judged for;
run as root it only warns about another user's file, with no command, and fails when the files
belong to two users besides root.

**Why.** The configuration says which manifests to use and can name a command to run for a
secret; a manifest carries the runner package's checksum. Whoever can write either chooses what
runs. A file created under umask `002` is `0664`; a file created from another account belongs to
that account.

**What to do.**

1. If anyone you do not trust could have written the file, compare its contents (in the
   configuration, above all the secret references and each pool's `image_manifest`; in a
   manifest, `source` and `[runner]`) with what you meant to write. `mayfly config validate
   <config>` and `mayfly image verify <manifest>` check that it is well formed, not that it is
   yours. Limitation: neither looks at the owner or the mode.
2. Run the command the line prints (`chmod go-w` takes write access from group and others and
   changes nothing else; `chown` gives the file to the user `mayflyd` runs as).
3. Start `mayflyd` again. A file with both faults is refused for its owner first.

**A `folders` warning** in `mayfly doctor` names a folder or link above the configuration or a
manifest through which another user could swap the file. `mayflyd` still starts. The line says
which of two things it found:

- *group or others can write to this folder*: take that access away (`chmod go-w <folder>`), or
  move the file to a folder only you can write.
- *belongs to uid N* (a folder or a symlink): `chmod go-w` does not fix this. It is judged for
  the user `doctor` runs as, so first run `doctor` as `mayflyd`'s user. If it still warns, move
  the file, or give the folder or link to that user or root (`sudo chown`, `-h` for a link).

A folder several programs share, such as a package manager's `etc`, may be writable by every
administrator or belong to one: move the file rather than change the folder.

A symlinked file is judged by the file it points to, which is also what the command changes.
Limitations: `mayflyd` looks only when it starts, so a change made while it runs is seen at the
next start (`mayfly doctor` looks each time it runs), and mayfly reads no ACL
(`doc/security.md`).
