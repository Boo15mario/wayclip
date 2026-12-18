Name:           wayclip
Version:        0.1.1
Release:        1%{?dist}
Summary:        Clipboard history for Wayland via ext-data-control (daemon + GTK4 client)

License:        MIT
URL:            https://github.com/Boo15mario/wayclip
Source0:        %{name}-%{version}.tar.gz
# cargo vendor output (crates.io dependency closure). The COPR
# builders have no network access, so the build runs fully offline
# against this vendor tree; see the .cargo config written in %%prep.
# The upstream tree ships no Cargo.lock; the lockfile in Source0 was
# generated once with cargo generate-lockfile at packaging time and
# is part of the packaging, not of the component source.
Source1:        %{name}-%{version}-vendor.tar.xz

ExclusiveArch:  %{rust_arches}

BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  gcc
BuildRequires:  pkg-config
BuildRequires:  pkgconfig(gtk4)
BuildRequires:  pkgconfig(wayland-client)

%description
Wayclip is a clipboard history manager for Wayland. The daemon
(wayclip-daemon) watches the clipboard through the standardised
ext-data-control protocol — the protocol Mir/MiracleWM implements;
Boo15mario's fork carries the port from the wlroots-only
zwlr_data_control protocol to ext-data-control — and stores
history in a local SQLite database. The GTK4 client (wayclip)
browses the history over the daemon's IPC socket and pastes the
chosen entry back.

The daemon build was verified under MiracleWM 0.11 on 2026-12-18:
it bound ext-data-control with no protocol error and recorded and
served history entries (see the wayclip-port notes in the Access
OS WM component staging).

This package is built for Access OS, a Fedora Remix. It is not
provided or supported by the Fedora Project.

%prep
%autosetup -n %{name}-%{version}
# Vendored crates for the offline COPR build.
mkdir -p .cargo
tar -xJf %{SOURCE1} -C .cargo --strip-components=1 || tar -xJf %{SOURCE1}
cat > .cargo/config.toml <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"
[source.vendored-sources]
directory = ".cargo/vendor"
EOF

%build
export CARGO_HOME=$PWD/.cargo-home
cargo build --release --locked --offline

%install
install -d %{buildroot}%{_bindir}
install -p -m 0755 target/release/wayclip-daemon %{buildroot}%{_bindir}/wayclip-daemon
install -p -m 0755 target/release/wayclip %{buildroot}%{_bindir}/wayclip

%files
%license LICENSE
%doc README.md
%{_bindir}/wayclip-daemon
%{_bindir}/wayclip

%changelog
* Fri Dec 18 2026 Alek Don Balaberda <alek@boo15mario.com> - 0.1.1-1
- Initial package of wayclip 0.1.1 (Boo15mario fork with the
  ext-data-control port) for the Access OS COPR: wayclip-daemon
  and the GTK4 wayclip client. Crates.io dependencies are
  vendored (Source1) because the COPR builders have no network
  access; the Cargo.lock was generated at packaging time
  (upstream ships none).
