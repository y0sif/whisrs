{
  description = "Voice for the Linux desktop: dictation, read-aloud, meeting transcription, voice-driven LLM commands and coding agents, with Groq, Deepgram, OpenAI or offline whisper.cpp.";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};

        nativeBuildInputs = with pkgs; [
          pkg-config
          cmake
          llvmPackages.clang
          rustPlatform.bindgenHook
        ];

        buildInputs = with pkgs; [
          alsa-lib
          libxkbcommon
        ];

        mkWhisrs = { features ? [ ], nativeExtra ? [ ], buildExtra ? [ ] }:
          pkgs.rustPlatform.buildRustPackage {
            pname = "whisrs";
            version = "0.3.0";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            buildFeatures = features;

            # CI runs the test suite; skipping it here keeps an install to one build.
            doCheck = false;

            nativeBuildInputs = nativeBuildInputs ++ nativeExtra;
            buildInputs = buildInputs ++ buildExtra;

            postInstall = ''
              # The shipped rule is written against the FHS setfacl path, which does
              # not exist here — without this the ACL fallback is a silent no-op.
              substituteInPlace contrib/70-whisrs.rules \
                --replace-fail /usr/bin/setfacl ${pkgs.acl}/bin/setfacl

              # systemd resolves a non-absolute ExecStart against a compile-time
              # search path, never $PATH, and no store path is ever in it — the
              # packaged unit would name a binary systemd cannot find.
              substituteInPlace contrib/whisrs.service \
                --replace-fail ExecStart=whisrsd ExecStart=$out/bin/whisrsd

              install -Dm644 contrib/whisrs.1 $out/share/man/man1/whisrs.1
              install -Dm644 contrib/whisrsd.1 $out/share/man/man1/whisrsd.1
              install -Dm644 contrib/70-whisrs.rules $out/lib/udev/rules.d/70-whisrs.rules
              install -Dm644 contrib/whisrs.service $out/lib/systemd/user/whisrs.service
            '';

            meta = with pkgs.lib; {
              description = "Voice for the Linux desktop: dictation, read-aloud, meeting transcription, voice-driven LLM commands and coding agents, with Groq, Deepgram, OpenAI or offline whisper.cpp.";
              homepage = "https://github.com/y0sif/whisrs";
              license = licenses.mit;
              platforms = platforms.linux;
              mainProgram = "whisrs";
            };
          };
      in
      {
        packages = {
          default = mkWhisrs { };

          vulkan = mkWhisrs {
            features = [ "vulkan" ];
            nativeExtra = [ pkgs.shaderc ];
            buildExtra = with pkgs; [ vulkan-headers vulkan-loader spirv-headers ];
          };
        };

        devShells.default = pkgs.mkShell {
          inherit buildInputs;
          nativeBuildInputs = nativeBuildInputs ++ (with pkgs; [
            cargo
            rustc
            rust-analyzer
            clippy
            rustfmt
          ]);

          LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
        };
      }
    );
}
