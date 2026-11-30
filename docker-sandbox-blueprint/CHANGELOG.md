# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.5.1](https://github.com/aartintelligent/docker-sandbox/compare/docker-sandbox-blueprint-v0.5.0...docker-sandbox-blueprint-v0.5.1) - 2026-11-30

### Added

- *(client)* let a program wait for the tasks its client runs to their end ([#108](https://github.com/aartintelligent/docker-sandbox/pull/108))

### Documentation

- *(audit)* measure what the crates left unmeasured, and document it ([#121](https://github.com/aartintelligent/docker-sandbox/pull/121))
- *(blueprint)* keep to what the audit measured of the network rules ([#107](https://github.com/aartintelligent/docker-sandbox/pull/107))

### Fixed

- *(blueprint)* apply the HTTP rules and push the keys of a launch before its start ([#122](https://github.com/aartintelligent/docker-sandbox/pull/122))
- *(blueprint)* carry a shutdown given up through to the removal of its sandbox ([#110](https://github.com/aartintelligent/docker-sandbox/pull/110))

## [0.5.0](https://github.com/aartintelligent/docker-sandbox/compare/docker-sandbox-blueprint-v0.4.0...docker-sandbox-blueprint-v0.5.0) - 2026-11-29

### Added

- *(blueprint)* launch a spec on a package held in memory ([#98](https://github.com/aartintelligent/docker-sandbox/pull/98))
- *(kit)* forge mixins over every kit of a compiled package ([#97](https://github.com/aartintelligent/docker-sandbox/pull/97))
- *(blueprint)* give a sandbox the keys of an agent, whatever its base kit ([#96](https://github.com/aartintelligent/docker-sandbox/pull/96))
- *(blueprint)* refuse further mounts without a workspace, as the daemon does ([#95](https://github.com/aartintelligent/docker-sandbox/pull/95))
- *(blueprint)* give a sandbox the keys its agent takes, from the environment ([#85](https://github.com/aartintelligent/docker-sandbox/pull/85))
- *(blueprint)* apply the http rules of a spec once it runs ([#78](https://github.com/aartintelligent/docker-sandbox/pull/78))
- *(blueprint)* leave out the optional keys no kit declares ([#77](https://github.com/aartintelligent/docker-sandbox/pull/77))
- *(blueprint)* [**breaking**] remove the sandbox of a launch nobody takes ([#76](https://github.com/aartintelligent/docker-sandbox/pull/76))
- *(blueprint)* launch from a cache or a compiled package ([#75](https://github.com/aartintelligent/docker-sandbox/pull/75))
