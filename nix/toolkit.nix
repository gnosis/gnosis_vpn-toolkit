# toolkit.nix - gnosis_vpn-toolkit workspace package definitions
#
# Adapted from gnosis_vpn-client's nix/gnosisvpn.nix; `binary-<name>` builds one `--bin`, `binary-toolkit-<arch>` all `--bins`.
# Notes vs the client:
#   * no libmnl / libnftnl / sqlite (no killswitch / routing / db) — reqwest's
#     openssl + cacert come from nix-lib's defaults, so no extra build inputs.
#   * no shell completions, no system-test derivation.
#   * cargo-audit is an app (`nix run .#audit`), not a check — see flake.nix.
{
  lib,
  nixLib,
  self,
  pkgs,
  craneLib,
}:

let
  fs = lib.fileset;
  # `unknown` fallback covers a freshly-initialized repo with no commits yet,
  # where neither shortRev nor dirtyShortRev exists.
  rev = toString (self.shortRev or self.dirtyShortRev or "unknown");

  builders = nixLib.mkRustBuilders {
    rustToolchainFile = ../rust-toolchain.toml;
  };

  sources = {
    main = nixLib.mkSrc {
      inherit fs;
      root = ../.;
      extraFiles = [
        ../gnosis_vpn-update/gnosisvpn-public-key.asc
        # Loader-window source: build.rs osacompiles it into the app-bundle
        # zip that is `include_bytes!`-embedded into the binary.
        ../gnosis_vpn-update/assets/update-loader.applescript
      ];
    };
    test = nixLib.mkTestSrc {
      inherit fs;
      root = ../.;
      # The manifest fixture data files are read by the check tests at
      # CARGO_MANIFEST_DIR/tests/fixtures; include them so the sandboxed test
      # source has them (mkTestSrc only picks up `.rs`/`.toml` files by default).
      extraFiles = [
        ../gnosis_vpn-update/gnosisvpn-public-key.asc
        # The (darwin) test build's build.rs osacompiles the loader app zip
        # that the crate `include_bytes!`s.
        ../gnosis_vpn-update/assets/update-loader.applescript
        ../gnosis_vpn-update/tests/fixtures/macos-arm64.json
        ../gnosis_vpn-update/tests/fixtures/macos-arm64.json.asc
        ../gnosis_vpn-update/tests/fixtures/linux-amd64.json
        ../gnosis_vpn-update/tests/fixtures/linux-amd64.json.asc
        ../gnosis_vpn-update/tests/fixtures/linux-arm64.json
        ../gnosis_vpn-update/tests/fixtures/linux-arm64.json.asc
        ../gnosis_vpn-update/tests/fixtures/linux-amd64-semver-snapshot.json
      ];
    };
    deps = nixLib.mkDepsSrc {
      inherit fs;
      root = ../.;
    };
    # deny.toml for the cargoDeny license check
    checks = nixLib.mkSrc {
      inherit fs;
      root = ../.;
      extraFiles = [
        ../deny.toml
      ];
    };
  };

  # Target-specific package sets for cross-compiled Linux builds.
  x86_64LinuxStaticPkgs = pkgs.pkgsCross.musl64.pkgsStatic;
  aarch64LinuxStaticPkgs = pkgs.pkgsCross.aarch64-multiplatform-musl.pkgsStatic;

  # Parameters required for musl static builds that nix-lib does not cover.
  # nix-lib handles CARGO_BUILD_TARGET, CARGO_TARGET_*_LINKER, +crt-static, and
  # openssl paths. We only need to disable the fortify hardening flag (musl
  # incompatible) and, per arch, point cc-rs at the right cross compiler for the
  # C built by aws-lc-sys / ring.
  mkLinuxStaticEnv = _staticPkgs: {
    hardeningDisable = [ "fortify" ];
  };

  mkWithStaticEnv =
    env: drv:
    drv.overrideAttrs (
      prev:
      env
      // {
        cargoArtifacts =
          if prev.cargoArtifacts != null then prev.cargoArtifacts.overrideAttrs (_: env) else null;
      }
    );

  withX86_64LinuxStaticEnv = mkWithStaticEnv (
    mkLinuxStaticEnv x86_64LinuxStaticPkgs
    // {
      CC_x86_64_unknown_linux_musl = "${x86_64LinuxStaticPkgs.stdenv.cc}/bin/x86_64-unknown-linux-musl-gcc";
      CXX_x86_64_unknown_linux_musl = "${x86_64LinuxStaticPkgs.stdenv.cc}/bin/x86_64-unknown-linux-musl-g++";
    }
  );

  withAarch64LinuxStaticEnv = mkWithStaticEnv (
    mkLinuxStaticEnv aarch64LinuxStaticPkgs
    // {
      CC_aarch64_unknown_linux_musl = "${aarch64LinuxStaticPkgs.stdenv.cc}/bin/aarch64-unknown-linux-musl-gcc";
      CXX_aarch64_unknown_linux_musl = "${aarch64LinuxStaticPkgs.stdenv.cc}/bin/aarch64-unknown-linux-musl-g++";
    }
  );

  # Darwin: set CARGO_BUILD_RUSTFLAGS with +crt-static and system libiconv flags,
  # then rewrite any Nix store libiconv references to /usr/lib so the binary
  # works outside of Nix.
  withDarwinStaticFlags =
    drv:
    drv.overrideAttrs (prev: {
      CARGO_BUILD_RUSTFLAGS = "-C target-feature=+crt-static -C link-arg=-L/usr/lib -C link-arg=-liconv";

      postInstall =
        lib.optionalString (prev ? postInstall && prev.postInstall != null) prev.postInstall
        + ''
          for bin in $(find "$out/bin" -type f); do
            linked_iconv=$(otool -L "$bin" | grep "/nix/store/.*libiconv.*dylib" | awk '{print $1}')

            if [ -n "$linked_iconv" ]; then
              echo "Rewriting $bin - found nix libiconv reference: $linked_iconv"
              install_name_tool -change "$linked_iconv" "/usr/lib/libiconv.2.dylib" "$bin"
              echo "Fixed libiconv path"
            else
              echo "Not rewriting $bin - no nix libiconv reference found"
            fi
          done
        '';
    });

  # Shared build args over the whole workspace. `prependPackageName = false`
  # skips the automatic `-p gnosis_vpn-toolkit` that nix-lib would derive from
  # [workspace.metadata.crane].name — it has no matching package in this virtual
  # workspace. Binary derivations select their target via `extraCargoArgs`
  # (`--bin <name>` or `--bins`); the checks pass none, so tests/clippy/docs stay
  # workspace-wide (`cargoTestExtraArgs` defaults to `--workspace`). A `--bin`
  # on the checks would restrict `cargo test` and silently skip the lib tests.
  mkToolkitBuildArgs =
    {
      src,
      depsSrc,
      extraCargoArgs ? "",
    }:
    {
      inherit src depsSrc rev;
      prependPackageName = false;
      cargoExtraArgs = extraCargoArgs;
      cargoToml = ../Cargo.toml;
    };
in
{
  # Local builds, one binary each
  binary-gnosis_vpn-migrate = builders.local.callPackage nixLib.mkRustPackage (mkToolkitBuildArgs {
    src = sources.main;
    depsSrc = sources.deps;
    extraCargoArgs = "--bin gnosis_vpn-migrate";
  });

  binary-gnosis_vpn-migrate-dev = builders.local.callPackage nixLib.mkRustPackage (
    (mkToolkitBuildArgs {
      src = sources.main;
      depsSrc = sources.deps;
      extraCargoArgs = "--bin gnosis_vpn-migrate";
    })
    // {
      CARGO_PROFILE = "dev";
    }
  );

  binary-gnosis_vpn-update = builders.local.callPackage nixLib.mkRustPackage (mkToolkitBuildArgs {
    src = sources.main;
    depsSrc = sources.deps;
    extraCargoArgs = "--bin gnosis_vpn-update";
  });

  binary-gnosis_vpn-update-dev = builders.local.callPackage nixLib.mkRustPackage (
    (mkToolkitBuildArgs {
      src = sources.main;
      depsSrc = sources.deps;
      extraCargoArgs = "--bin gnosis_vpn-update";
    })
    // {
      CARGO_PROFILE = "dev";
    }
  );

  # Cross-compiled — x86_64 Linux; CI publishes the `binary-toolkit-*` packages.
  binary-toolkit-x86_64-linux = withX86_64LinuxStaticEnv (
    builders.x86_64-linux.callPackage nixLib.mkRustPackage (mkToolkitBuildArgs {
      src = sources.main;
      depsSrc = sources.deps;
      extraCargoArgs = "--bins";
    })
  );

  binary-toolkit-x86_64-linux-dev = withX86_64LinuxStaticEnv (
    builders.x86_64-linux.callPackage nixLib.mkRustPackage (
      (mkToolkitBuildArgs {
        src = sources.main;
        depsSrc = sources.deps;
        extraCargoArgs = "--bins";
      })
      // {
        CARGO_PROFILE = "dev";
      }
    )
  );

  binary-gnosis_vpn-update-x86_64-linux = withX86_64LinuxStaticEnv (
    builders.x86_64-linux.callPackage nixLib.mkRustPackage (mkToolkitBuildArgs {
      src = sources.main;
      depsSrc = sources.deps;
      extraCargoArgs = "--bin gnosis_vpn-update";
    })
  );

  binary-gnosis_vpn-update-x86_64-linux-dev = withX86_64LinuxStaticEnv (
    builders.x86_64-linux.callPackage nixLib.mkRustPackage (
      (mkToolkitBuildArgs {
        src = sources.main;
        depsSrc = sources.deps;
        extraCargoArgs = "--bin gnosis_vpn-update";
      })
      // {
        CARGO_PROFILE = "dev";
      }
    )
  );

  # Cross-compiled — aarch64 Linux
  binary-toolkit-aarch64-linux = withAarch64LinuxStaticEnv (
    builders.aarch64-linux.callPackage nixLib.mkRustPackage (mkToolkitBuildArgs {
      src = sources.main;
      depsSrc = sources.deps;
      extraCargoArgs = "--bins";
    })
  );

  binary-toolkit-aarch64-linux-dev = withAarch64LinuxStaticEnv (
    builders.aarch64-linux.callPackage nixLib.mkRustPackage (
      (mkToolkitBuildArgs {
        src = sources.main;
        depsSrc = sources.deps;
        extraCargoArgs = "--bins";
      })
      // {
        CARGO_PROFILE = "dev";
      }
    )
  );

  binary-gnosis_vpn-update-aarch64-linux = withAarch64LinuxStaticEnv (
    builders.aarch64-linux.callPackage nixLib.mkRustPackage (mkToolkitBuildArgs {
      src = sources.main;
      depsSrc = sources.deps;
      extraCargoArgs = "--bin gnosis_vpn-update";
    })
  );

  binary-gnosis_vpn-update-aarch64-linux-dev = withAarch64LinuxStaticEnv (
    builders.aarch64-linux.callPackage nixLib.mkRustPackage (
      (mkToolkitBuildArgs {
        src = sources.main;
        depsSrc = sources.deps;
        extraCargoArgs = "--bin gnosis_vpn-update";
      })
      // {
        CARGO_PROFILE = "dev";
      }
    )
  );

  binary-gnosis_vpn-telemetry = builders.local.callPackage nixLib.mkRustPackage (mkToolkitBuildArgs {
    src = sources.main;
    depsSrc = sources.deps;
    extraCargoArgs = "--bin gnosis_vpn-telemetry";
  });

  binary-gnosis_vpn-telemetry-dev = builders.local.callPackage nixLib.mkRustPackage (
    (mkToolkitBuildArgs {
      src = sources.main;
      depsSrc = sources.deps;
      extraCargoArgs = "--bin gnosis_vpn-telemetry";
    })
    // {
      CARGO_PROFILE = "dev";
    }
  );

  # Tests / QA
  toolkit-test = builders.local.callPackage nixLib.mkRustPackage (
    (mkToolkitBuildArgs {
      src = sources.test;
      depsSrc = sources.deps;
    })
    // {
      runTests = true;
    }
  );

  toolkit-clippy = builders.local.callPackage nixLib.mkRustPackage (
    (mkToolkitBuildArgs {
      src = sources.main;
      depsSrc = sources.deps;
    })
    // {
      runClippy = true;
    }
  );

  toolkit-docs = builders.localNightly.callPackage nixLib.mkRustPackage (
    (mkToolkitBuildArgs {
      src = sources.main;
      depsSrc = sources.deps;
    })
    // {
      buildDocs = true;
    }
  );

  # Audit licenses
  toolkit-licenses = craneLib.cargoDeny {
    src = sources.checks;
  };

  # macOS — aarch64
  #
  # Use `builders.local` rather than `builders.aarch64-darwin`. flake.nix
  # exposes these two outputs only on the aarch64-darwin system (guarded with
  # `optionalAttrs isDarwin`; the Linux systems expose the cross-compiled
  # musl outputs above instead), so they are always evaluated and built on a
  # native aarch64-darwin host — `builders.local` is therefore already the
  # aarch64-darwin builder, and a native darwin build is behaviorally identical
  # to nix-lib's `aarch64-darwin` builder (isCross collapses to false,
  # crossSystem to localSystem).
  #
  # This also avoids a bug in nix-lib's `mkAarch64DarwinBuilder`
  # (lib/rust-builders.nix): it computes `isNative` by passing an un-elaborated
  # `lib.systems.examples.aarch64-darwin` to `lib.systems.equals`, which reads
  # `._withoutFunctions` on both operands and throws `attribute
  # '_withoutFunctions' missing` on current nixpkgs. The pinned nix-lib commit
  # is the latest on its default branch, so there is no fixed release to bump
  # to yet.
  binary-toolkit-aarch64-darwin = withDarwinStaticFlags (
    builders.local.callPackage nixLib.mkRustPackage (mkToolkitBuildArgs {
      src = sources.main;
      depsSrc = sources.deps;
      extraCargoArgs = "--bins";
    })
  );

  binary-toolkit-aarch64-darwin-dev = withDarwinStaticFlags (
    builders.local.callPackage nixLib.mkRustPackage (
      (mkToolkitBuildArgs {
        src = sources.main;
        depsSrc = sources.deps;
        extraCargoArgs = "--bins";
      })
      // {
        CARGO_PROFILE = "dev";
      }
    )
  );

  binary-gnosis_vpn-update-aarch64-darwin = withDarwinStaticFlags (
    builders.local.callPackage nixLib.mkRustPackage (mkToolkitBuildArgs {
      src = sources.main;
      depsSrc = sources.deps;
      extraCargoArgs = "--bin gnosis_vpn-update";
    })
  );

  binary-gnosis_vpn-update-aarch64-darwin-dev = withDarwinStaticFlags (
    builders.local.callPackage nixLib.mkRustPackage (
      (mkToolkitBuildArgs {
        src = sources.main;
        depsSrc = sources.deps;
        extraCargoArgs = "--bin gnosis_vpn-update";
      })
      // {
        CARGO_PROFILE = "dev";
      }
    )
  );
}
