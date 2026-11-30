# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.5.2](https://github.com/aartintelligent/docker-sandbox/compare/v0.5.1...v0.5.2) - 2026-11-30

### Fixed

- *(kit)* name a forged mixin image after its content ([#126](https://github.com/aartintelligent/docker-sandbox/pull/126))

## [0.5.1](https://github.com/aartintelligent/docker-sandbox/compare/v0.5.0...v0.5.1) - 2026-11-30

### Added

- *(client)* let clients share one Background ([#116](https://github.com/aartintelligent/docker-sandbox/pull/116))
- *(client)* let a program wait for the tasks its client runs to their end ([#108](https://github.com/aartintelligent/docker-sandbox/pull/108))

### Documentation

- *(audit)* measure what the crates left unmeasured, and document it ([#121](https://github.com/aartintelligent/docker-sandbox/pull/121))

### Fixed

- *(blueprint)* apply the HTTP rules and push the keys of a launch before its start ([#122](https://github.com/aartintelligent/docker-sandbox/pull/122))

## [0.5.0](https://github.com/aartintelligent/docker-sandbox/compare/v0.4.0...v0.5.0) - 2026-11-29

### Added

- *(blueprint)* refuse further mounts without a workspace, as the daemon does ([#95](https://github.com/aartintelligent/docker-sandbox/pull/95))

### Documentation

- *(sandbox)* say that the daemon sets no variable for the env_name of a custom secret ([#94](https://github.com/aartintelligent/docker-sandbox/pull/94))
- *(workspace)* present the blueprint in the client readme, and say 1.0 is not out yet ([#88](https://github.com/aartintelligent/docker-sandbox/pull/88))

### Fixed

- *(workspace)* require one exact version between the published crates ([#74](https://github.com/aartintelligent/docker-sandbox/pull/74))

## [0.4.0](https://github.com/aartintelligent/docker-sandbox/compare/v0.3.1...v0.4.0) - 2026-11-28

### Added

- *(sandbox)* say whether a kit package suits a daemon ([#53](https://github.com/aartintelligent/docker-sandbox/pull/53))

### Fixed

- *(sandbox)* read a creation to its end and delete what nobody took ([#50](https://github.com/aartintelligent/docker-sandbox/pull/50))
- *(sandbox)* stage kit packages under a name no other save shares ([#48](https://github.com/aartintelligent/docker-sandbox/pull/48))

## [0.3.0](https://github.com/aartintelligent/docker-sandbox/compare/v0.2.0...v0.3.0) - 2026-11-27

### Added

- *(sandbox)* [**breaking**] hold kit packages in memory and save them when they are to be kept ([#38](https://github.com/aartintelligent/docker-sandbox/pull/38))
- *(sandbox)* name agents and find the hosts of their keys in their kits ([#37](https://github.com/aartintelligent/docker-sandbox/pull/37))
- *(sandbox)* [**breaking**] check the hosts of network rules as the cli checks them ([#35](https://github.com/aartintelligent/docker-sandbox/pull/35))
- *(audit)* measure how the proxy applies the network rules of a sandbox ([#34](https://github.com/aartintelligent/docker-sandbox/pull/34))
- *(sandbox)* stream image exports and build agent creation requests ([#29](https://github.com/aartintelligent/docker-sandbox/pull/29))

### Changed

- *(sandbox)* [**breaking**] move kit forging and compiling into the docker-sandbox-kit crate ([#30](https://github.com/aartintelligent/docker-sandbox/pull/30))

## [0.2.0](https://github.com/aartintelligent/docker-sandbox/compare/v0.1.1...v0.2.0) - 2026-11-27

### Added

- *(sandbox)* give agents their api key through the proxy alone ([#20](https://github.com/aartintelligent/docker-sandbox/pull/20))
- *(sandbox)* rebuild base kits from their image without the sbx cli ([#16](https://github.com/aartintelligent/docker-sandbox/pull/16))
- *(sandbox)* forge kit packages without the sbx cli ([#15](https://github.com/aartintelligent/docker-sandbox/pull/15))
- *(sandbox)* [**breaking**] report withheld credentials and wipe secrets from memory ([#14](https://github.com/aartintelligent/docker-sandbox/pull/14))

### Changed

- *(sandbox)* type the descriptors and artifacts kit forging writes ([#17](https://github.com/aartintelligent/docker-sandbox/pull/17))

### Documentation

- *(sandbox)* present the kits forged without the sbx cli ([#24](https://github.com/aartintelligent/docker-sandbox/pull/24))

### Fixed

- *(sandbox)* order effective capabilities as the cli for kit credentials ([#21](https://github.com/aartintelligent/docker-sandbox/pull/21))

## [0.1.1](https://github.com/aartintelligent/docker-sandbox/compare/v0.1.0...v0.1.1) - 2026-11-25

### Documentation

- *(workspace)* name the repository docker-sandbox in the docs ([#9](https://github.com/aartintelligent/docker-sandbox/pull/9))

## [0.1.0](https://github.com/aartintelligent/docker-sandbox/releases/tag/v0.1.0) - 2026-11-24

### Added

- *(sandbox)* add the typed client of the sandboxd socket
