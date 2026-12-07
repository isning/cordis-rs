# T074–T077 Linux x64 glibc addon provenance

The historical verifier SHA-256 is
`e50fcd72bb37a2020b4e42ca5efd59a8ece224ba23ca7a63ca61534dd5f90705`.
The parent inventory and the T074–T077 documentation at import commit
`4f69e88c037a8e0620ad091fb03d14b0c35b3fe1` did not identify recoverable bytes
or a build recipe for that digest.

Two independent extractions of `git archive fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159 native/system`
built the Linux x64 glibc addon using the upstream `native/system/scripts/build.ts --host-addon-only`.
The command ran with Node 24.21.0 from
`/nix/store/gxq2cd70i077rah1d4hkzc1lpq8q4pv8-nodejs-24.21.0` and `cc` supplied by
`/nix/store/xjvnndnlp58385j5wvb55xzfyvh8zdmp-clang-wrapper-21.1.8`
with GCC 16.2.0 startup objects. Both outputs independently produced SHA-256
`6a71a8b16800fca0033298e2ef17b8e3053680ebd070c40bb0968e82ed3b3227`
before comparison against the staged browser fixture. Clang 21.1.8 with GCC 15.2.0
startup objects instead reproduced
`93b6e6fd7bce1aa052c5472eb55287411a3aa11019d284e459686be1a0375a3a`.

The supplied published NPM package `@deepseek-ai/node-addon-system-linux-x64@0.1.2`
matched its supplied distribution integrity
`sha512-S2aPVHvYCpNCppCFyNlooMYuTB7ucK5lvD9oXQQ42v5Z2s5AoaiCdjz9r2l+ED2rI5oS1x0cUZmKjJH2dxV0pg==`.
Its archived glibc binary had SHA-256
`54a9c25c05186c17520f6b7a5ced5f005752c08044c3eb76524cd517287600bc`.
Package version alone does not establish the historical build inputs.

To verify a fixture built with the recorded inputs, run the existing ticket
verifier with `CORDIS_T074_T077_ADDON_AUTHORITY=pinned-source-rebuild`.
The default `historical` profile still requires the original digest. Each
profile requires its own exact digest and retains the verifier's before/after
fixture integrity and browser receipt checks.
