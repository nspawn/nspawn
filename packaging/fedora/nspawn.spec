# The vendored crates come as a second source, since the builders have no network.
%global selinuxtype targeted

# The one version to change: the upstream tag (Cargo.toml's). A pre-release tag
# like 1.0.0-beta.1 becomes Version 1.0.0, Release 0.1.beta1, as Fedora wants.
%global upstream_version 3.4.0
%{lua:
  local tag = rpm.expand("%{upstream_version}")
  local base, pre = tag:match("^([%d.]+)%-beta%.(%d+)$")
  if base then
    rpm.define("base_version " .. base)
    rpm.define("base_release 0.1.beta" .. pre)
  else
    rpm.define("base_version " .. tag)
    rpm.define("base_release 1")
  end
}

Name:           nspawn
Version:        %{base_version}
Release:        %{base_release}%{?dist}
Summary:        Docker-like management of systemd-nspawn machines
License:        MIT OR Apache-2.0
URL:            https://github.com/nspawn/nspawn
Source0:        %{name}-%{upstream_version}.tar.gz
Source1:        %{name}-%{upstream_version}-vendor.tar.xz

BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  systemd-rpm-macros
Requires:       systemd-container
Requires:       iproute
Requires:       nftables
Recommends:     (%{name}-selinux if selinux-policy-%{selinuxtype})
# Without it only root can call the service.
Recommends:     polkit
# --interface with a wifi adapter on an app machine moves the phy with it.
Recommends:     iw
%{?systemd_requires}

%description
nspawn pulls OCI images from a registry, keeps them as shared layers, and
runs them as systemd-nspawn machines with a bridge network, published ports
and volumes, driven over the D-Bus APIs of systemd and machined. The work is
done by a service on the system bus, org.nspawn; the command line is its
client.

%package selinux
Summary:        SELinux policy for the nspawn service
BuildArch:      noarch
BuildRequires:  selinux-policy-devel
BuildRequires:  bzip2
Requires:       selinux-policy-%{selinuxtype}
Requires(post): selinux-policy-%{selinuxtype}
%{?selinux_requires}

%description selinux
The nspawn_t domain the org.nspawn service runs in on hosts with SELinux,
with the rules that let the system bus relay the pipes and pseudo terminals
it hands to its clients.

%prep
%setup -q -n %{name}-%{upstream_version}
tar xf %{SOURCE1}
mkdir -p .cargo
cat > .cargo/config.toml <<'CARGO'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
CARGO

%build
cargo build --release --offline
# Written from the command line's own definition, so they cannot drift from it.
for shell in bash zsh fish; do
    ./target/release/%{name} completions ${shell} > %{name}.${shell}
done
./target/release/%{name} manpage > %{name}.1
make -f %{_datadir}/selinux/devel/Makefile -C packaging/selinux %{name}.pp
bzip2 -9 packaging/selinux/%{name}.pp

%install
install -D -m 0755 target/release/%{name} %{buildroot}%{_bindir}/%{name}
install -D -m 0644 packaging/systemd/%{name}.service %{buildroot}%{_unitdir}/%{name}.service
install -D -m 0644 packaging/systemd/journald@%{name}.conf %{buildroot}%{_prefix}/lib/systemd/journald@%{name}.conf
install -D -m 0644 packaging/systemd/%{name}-api@.socket %{buildroot}%{_unitdir}/%{name}-api@.socket
install -D -m 0644 packaging/systemd/%{name}-api@.service %{buildroot}%{_unitdir}/%{name}-api@.service
install -D -m 0644 packaging/systemd/%{name}-api.socket %{buildroot}%{_unitdir}/%{name}-api.socket
install -D -m 0644 packaging/systemd/%{name}-api.service %{buildroot}%{_unitdir}/%{name}-api.service
install -D -m 0644 packaging/systemd/%{name}-auto-update.service %{buildroot}%{_unitdir}/%{name}-auto-update.service
install -D -m 0644 packaging/systemd/%{name}-auto-update.timer %{buildroot}%{_unitdir}/%{name}-auto-update.timer
install -D -m 0644 packaging/dbus/org.nspawn.service %{buildroot}%{_datadir}/dbus-1/system-services/org.nspawn.service
install -D -m 0644 packaging/dbus/org.nspawn.conf %{buildroot}%{_datadir}/dbus-1/system.d/org.nspawn.conf
install -D -m 0644 packaging/polkit/org.nspawn.policy %{buildroot}%{_datadir}/polkit-1/actions/org.nspawn.policy
install -D -m 0644 %{name}.bash %{buildroot}%{_datadir}/bash-completion/completions/%{name}
install -D -m 0644 %{name}.zsh %{buildroot}%{_datadir}/zsh/site-functions/_%{name}
install -D -m 0644 %{name}.fish %{buildroot}%{_datadir}/fish/vendor_completions.d/%{name}.fish
install -D -m 0644 %{name}.1 %{buildroot}%{_mandir}/man1/%{name}.1
install -D -m 0644 packaging/selinux/%{name}.pp.bz2 %{buildroot}%{_datadir}/selinux/packages/%{selinuxtype}/%{name}.pp.bz2
install -D -m 0644 packaging/selinux/%{name}.if %{buildroot}%{_datadir}/selinux/devel/include/contrib/%{name}.if
install -d -m 0755 %{buildroot}%{_sysconfdir}/%{name}
install -d -m 0711 %{buildroot}%{_sharedstatedir}/%{name}

%check
cargo test --release --offline

%post
%systemd_post %{name}.service %{name}-auto-update.timer %{name}-api.socket

%preun
%systemd_preun %{name}.service %{name}-auto-update.timer %{name}-api.socket

%postun
%systemd_postun_with_restart %{name}.service
%systemd_postun %{name}-auto-update.timer %{name}-api.socket

%pre selinux
%selinux_relabel_pre -s %{selinuxtype}

%preun selinux
if [ $1 -eq 0 ]; then
    # Before the module goes: a process of nspawn left running would be in a domain the
    # policy no longer defines, where every access is denied and not even systemd can
    # signal it.
    systemctl stop %{name}.service %{name}-api.service '%{name}-api@*.service' '%{name}-health-*.service' %{name}-auto-update.service >/dev/null 2>&1 || :
    %selinux_relabel_pre -s %{selinuxtype}
fi

%post selinux
%selinux_modules_install -s %{selinuxtype} %{_datadir}/selinux/packages/%{selinuxtype}/%{name}.pp.bz2

%postun selinux
if [ $1 -eq 0 ]; then
    %selinux_modules_uninstall -s %{selinuxtype} %{name}
    # The binary and the store get the labels of the policy without the module back:
    # with the types it defined gone, systemd could not run the binary any more.
    %selinux_relabel_post -s %{selinuxtype}
fi

%posttrans selinux
%selinux_relabel_post -s %{selinuxtype}

%files
%license LICENSE LICENSE-MIT LICENSE-APACHE
%doc README.md docs/USAGE.md docs/ARCHITECTURE.md docs/DBUS.md packaging/polkit/nspawn-wheel.rules
%{_bindir}/%{name}
%{_unitdir}/%{name}.service
%{_prefix}/lib/systemd/journald@%{name}.conf
%{_unitdir}/%{name}-api@.socket
%{_unitdir}/%{name}-api@.service
%{_unitdir}/%{name}-api.socket
%{_unitdir}/%{name}-api.service
%{_unitdir}/%{name}-auto-update.service
%{_unitdir}/%{name}-auto-update.timer
%{_datadir}/dbus-1/system-services/org.nspawn.service
%{_datadir}/dbus-1/system.d/org.nspawn.conf
%{_datadir}/polkit-1/actions/org.nspawn.policy
%{_datadir}/bash-completion/completions/%{name}
%{_datadir}/zsh/site-functions/_%{name}
%{_datadir}/fish/vendor_completions.d/%{name}.fish
%{_mandir}/man1/%{name}.1*
%dir %{_sysconfdir}/%{name}
%dir %attr(0711,root,root) %{_sharedstatedir}/%{name}

%files selinux
%{_datadir}/selinux/packages/%{selinuxtype}/%{name}.pp.bz2
%{_datadir}/selinux/devel/include/contrib/%{name}.if

%changelog
* Tue Dec 01 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 3.4.0-1
- An app's program gets a terminal only with -t, tty or Tty and an open input only with -i, stdin_open or OpenStdin, on its later starts too; run -d takes -i and -t, and create takes them; a program that opens /dev/stdout logs through a relay; hub ls leaves out a repository deleted while it lists.

* Tue Nov 24 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 3.3.2-1
- Programs may lock memory up to their memlock limit without CAP_IPC_LOCK; run -d of a program that ends at once succeeds when many machines start together; errors point to nspawn logs --all; ps says Up of a machine without a start time; a pull asks a busy registry again.

* Wed Nov 18 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 3.3.1-1
- The aarch64 build, which 3.3.0 lacked: a file's link count read for commit and export compiles on aarch64.

* Wed Nov 18 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 3.3.0-1
- save and load carry images as tar archives, commit makes an image of what a machine changed, export and import carry a machine's files as a tar, through the Docker API too; a machine in a user namespace keeps its files' capabilities; wait and run give the exit code once the machine is down; cp refuses a machine systemd is starting.

* Sat Nov 07 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 3.2.1-1
- Packages for aarch64, experimental: the RPM, the deb and the binary.

* Sat Nov 07 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 3.2.0-1
- Every command takes an image by its local name or its reference, a reference never a machine made from it; run of an image whose name its machine would get makes the machine beside it; TAB after logs -f offers the running machines.

* Sat Nov 07 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 3.1.0-1
- --device-cgroup-rule for devices that come and go; an app given devices of the host runs without a user namespace; binds of file systems that take no idmapped mount (overlayfs, devtmpfs) no longer keep an app in a user namespace from starting.

* Fri Nov 06 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 3.0.0-1
- The Docker Engine API with its changes: containers made, run, attached to, exec'd in, copied to and from and removed, images pulled and removed, volumes and networks made and joined, on a host socket with polkit per client; -P/--publish-all; variables with line breaks; --timezone auto copies the host's zone into a root that lacks it; no output lost to journald's rate limit.

* Wed Oct 28 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 2.4.0-1
- A port published without a host port takes a free one; image index entries are chosen by the platforms the host runs; -p, --dns-search and --add-host read more forms.

* Mon Oct 26 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 2.3.2-1
- needrestart leaves the machines and the units nspawn runs for them alone after an upgrade (/etc/needrestart/conf.d/nspawn.conf in the deb).

* Mon Oct 26 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 2.3.1-1
- Published on apt.nspawn.org and rpm.nspawn.org; an upgrade of the deb leaves the auto-update timer as it was.

* Sun Oct 25 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 2.3.0-1
- Layers applied inside their tree and checked against the config's diff_ids, ko images keep their program, arguments with newlines through /bin/sh, more flag forms read: -v modes and relative sources, --tmpfs options, --label KEY, --pids-limit -1; auto-update takes podman's policy values.

* Sat Oct 24 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 2.2.1-1
- An app's program and a build step find systemd-nspawn's NOTIFY_SOCKET again, as with 2.1.0: 2.2.0 emptied it, which libsystemd and Rust's sd-notify refuse.

* Sat Oct 24 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 2.2.0-1
- Machines keep their network under ufw, apps get an empty notify socket, compose mounts bind sources it cannot read, logs takes durations and --tail; compose and the builder follow their references more closely: start and down with dependencies, anonymous volumes, networks made anew, ADD of archives and URLs, the context's times and capabilities.

* Fri Oct 23 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 2.1.0-1
- Published ports answer on the host's IPv6 addresses too, through a proxy unit per machine; -p takes [IPv6]:HOST:CONTAINER and 0.0.0.0 keeps a port to IPv4.

* Wed Oct 21 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 2.0.1-1
- The unit tests pass in a clean build root without /etc/hostname, as pkgctl build makes.

* Wed Oct 21 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 2.0.0-1
- nspawn compose: the files and commands of docker compose on nspawn's machines; docs/COMPOSE.md lists what is supported.
- nspawn build runs Dockerfiles with a builder of nspawn's own, with a build cache (builder du, builder prune).
- A machine that mounts docker's socket gets a read-only Docker API there; nspawn auto-update moves labelled machines to the image their tag points to now.
- s6-overlay images run as PID 1; --init and --init=false choose; GPUs and CDI devices with --gpus and --device VENDOR/CLASS=NAME.
- --env-file, --label-file, --mount, --ip, ps -q/--filter/--format, inspect -f, images prune, system df, system prune, network connect and disconnect, wait and port.
- build -f names the Dockerfile; exec runs as the machine's user; kill ends an app's restarts on any signal without a stop signal of its own; a completed dependency runs until one run of it succeeds.

* Sat Oct 10 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.10.0-1
- --depends-on NAME[:started|healthy|completed][:optional] on run, create and start: the other machines start first, by systemd too, and the machine waits for the condition.
- nspawn generate [NAME...] prints the commands that make machines again: network create, then run -d with every flag each machine keeps.
- rm removes a machine together with the machines on its network named in the same command.

* Thu Oct 01 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.9.1-1
- TAB offers names and subcommands alone on an empty word; the flags come once the word starts with a dash, or where there is no name to offer.

* Thu Oct 01 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.9.0-1
- Name completion in bash, zsh and fish: machines, images, references, networks and volumes, asked from the service at each TAB.
- org.nspawn.Names hands out those names to any user without polkit.

* Mon Sep 28 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.8.0-1
- --log-driver local|journal|none, as docker takes it; local, the default, keeps a machine's output in journald's nspawn namespace, capped at 1 GiB.
- Booted machines start behind nspawn attach-exec, which connects their console to that namespace.
- nspawn-selinux lets the service connect to journald's stream socket.

* Mon Sep 28 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.7.2-1
- The tests pass when the package is built inside a systemd-nspawn machine.

* Mon Sep 28 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.7.1-1
- cp tries a lookup again when openat2 answers EAGAIN, which failed copies on a busy host.

* Mon Sep 28 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.7.0-1
- --memory-swap sets memory and swap together, as docker takes it.
- --timezone hands systemd-nspawn's Timezone= modes over; off keeps a zone set inside.
- A command entered with exec in an app on the bridge goes without CAP_SYS_BOOT.

* Sun Sep 27 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.6.1-1
- Apps outside a user namespace keep a default capability set plus SYS_BOOT, not CAP_SYS_ADMIN.
- cp leaves the kernel's file systems out; paths inside a machine must be plain.
- Layer downloads are bound by the declared size; a registry without a dot or port stays one.
- Fixes to ports, run/create/start flags, machines, images, the service, exec, health and cp.
- nspawn-selinux lets the service set process groups and read file system kinds.

* Sun Sep 27 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.6.0-1
- --interface moves a host interface, a wifi adapter with its phy included, into a machine.
- An app on the bridge gets its sysfs mounted inside its network namespace.
- update keeps the shared namespace of a --network container: machine.
- iw is recommended, for wifi adapters given to an app on the bridge.

* Sat Sep 26 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.5.2-1
- Offered under MIT or Apache-2.0 from this version on; the binary is 1.5.1's.

* Sat Sep 26 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.5.1-1
- A command whose version differs from the service's warns and says how to restart it.
- rm and images rm refuse a name nothing is behind.

* Sat Sep 26 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.5.0-1
- Signatures of the hub's images are verified at pull; --no-verify skips it.
- A signature policy per registry in nspawn.toml.
- The overlay module loads under SELinux on a freshly booted host.

* Fri Sep 25 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.4.0-1
- A machine in another machine's network with --network container:NAME.
- A group with --user, as docker's USER:GROUP.
- Pulls fetch three blobs at a time.

* Fri Sep 25 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.3.1-1
- The mstack backend is experimental and opt-in; auto is overlay everywhere.
  systemd 262 cannot boot managed user namespaces, so mstack is refused there.

* Fri Sep 25 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.3.0-1
- Several networks per machine with aliases, ports on one host address,
  healthchecks, secrets, docker's other run flags, restart, pause and top.

* Thu Sep 24 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.2.0-1
- run stays attached like docker run (-d for the background, --rm, -i, -t);
  user-defined networks; events, stats, update and kill.

* Thu Sep 24 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.1.2-1
- run: a machine made from an image and started in one step.

* Wed Sep 23 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.1.1-1
- Progress of pulls and pushes on the terminal; fixes for hosts without IPv6,
  the permissions of the state directory, exec and the removal of machines.

* Wed Sep 23 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.1.0-1
- Restart policies, resource limits, inspect and JSON output, labels, cp, rm
  and named volume management.

* Wed Sep 23 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.0.0-1
- First stable release.

* Tue Sep 22 2026 Eduard Tolosa <tolosaeduard@gmail.com> - 1.0.0-0.1.beta1
- First package: the org.nspawn service, its command line and the SELinux policy.
