# Runbook

What an operator does when mayfly refuses or reports something. OPS-04 writes the rest (see its
card); until then this file holds the entries of the tasks that needed one.

## `mayflyd` refuses a writable image manifest

<!-- Pinned by:
  the refusal in each role, its line and exit 78:
    crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_when_a_manifest_is_writable_in_the_all_role
    (and `_control_role`, `_data_role`)
  every pool's problem, named by its pool:
    crates/mayfly-composition/tests/manifest.rs::should_name_each_mismatch_when_a_manifest_disagrees_with_the_deployment
    crates/mayfly-cli/tests/operator.rs::should_name_the_second_pool_when_only_its_manifest_is_writable
  doctor's line and exit 1:
    crates/mayfly-cli/tests/operator.rs::should_fail_doctor_when_a_pool_manifest_is_writable
  the symlink:
    crates/mayfly-composition/tests/manifest.rs::should_judge_the_target_when_the_manifest_is_a_symlink
  the path quoted in the chmod:
    crates/mayfly-composition/tests/manifest.rs::should_quote_the_path_in_the_chmod_when_it_holds_a_space_and_a_quote
  What is marked a limitation has no test.
-->

**What you see.** `mayflyd`, in any role, exits 78 and prints, for each such pool:

```text
pools[0].image_manifest: /etc/mayfly/images/mac.toml is writable by group or others (mode 0664): whoever can write it chooses the runner (fix: chmod go-w '/etc/mayfly/images/mac.toml')
```

`mayfly doctor --config <config>` shows the same line in its `image_manifests` check and exits 1.

**Why.** The manifest carries the runner package's checksum, so whoever can write the file chooses
the runner your jobs run on. A file created under umask `002` is `0664`.

**What to do.**

1. If anyone but you could have written the file, compare its contents (above all `source` and
   `[runner]`) with what you meant to write. `mayfly image verify <manifest>` checks that it is
   well formed, not that it is yours. Limitation: it does not look at the file's mode.
2. Run the `chmod` the line prints (`sudo` if the file is not yours). It takes away write access
   for group and others and changes nothing else: `0664` becomes `0644`.
3. Start `mayflyd` again.

A symlinked manifest is judged by the file it points to, which is also what the `chmod` changes.
Limitations: `mayflyd` looks at the mode only when it starts, so a change made while it runs is
seen at the next start (`mayfly doctor` looks each time it runs); and mayfly does not look at the
file's owner or at its directory: keep the manifest and the directories above it writable only by root or the service
user (`doc/security.md`).
