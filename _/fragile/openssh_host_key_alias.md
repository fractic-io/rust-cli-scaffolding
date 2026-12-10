---
every: 180d
probe: ls "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/ | grep -E '^openssh-[0-9]' | sort -V | tail -1
---
# `connect` passes `HostKeyAlias` to `openssh` in a temporary config file

- Where: `connect` and `host_key_alias_config` in `src/networking/ssh.rs`.
- Why: `openssh`'s `SessionBuilder` (0.11) has no `HostKeyAlias` setter and
  no way to pass an arbitrary `-o`. Its `config_file` (`-F`) is the only way
  in. `-F` replaces `~/.ssh/config` and `/etc/ssh/ssh_config`, so the file
  `Include`s both after the alias. The file is deleted as soon as `connect`
  returns. That is safe because only the master `ssh` reads it, and the master
  has started by then. If a later `openssh` passed the file to the commands it
  runs through the master as well, those commands would fail on the missing
  file.
- Remove when: `openssh` can set `HostKeyAlias`, or pass any `-o`. Then set
  the alias through that, and delete `host_key_alias_config` with its test.
- Check: read the newest `openssh`'s `src/builder.rs` for a new setter or an
  options list, and grep `src/` for `config_file` to see where `-F` is
  passed. If anything changed, connect to a throwaway local `sshd` with
  `ssh_exec_command` and a `host_key_alias`, then run a second command on the
  same session.
