---
name: github-release-pipeline
description: Design, implement, and validate GitHub Actions build and release pipelines for repositories across one or more target platforms. Use for CI/CD workflow creation, cross-platform build matrices, artifact packaging, tag-driven releases, and pipeline diagnostics; not for one-off local builds.
metadata:
  short-description: Design GitHub build and release pipelines
---

# GitHub Release Pipeline

## Outcome

Create a pipeline that is appropriate for the target repository, not a copy of another project's workflow. It should build the project on every required platform, preserve exact build outputs, publish only from intended revisions, and make release failures visible. A successful tag push is not a successful release.

## Inspect the Repository First

Determine these facts before writing YAML:

- Languages, package managers, lockfiles, and the supported toolchain versions.
- Exact build, test, packaging, signing, and publication commands.
- Required operating systems and CPU architectures. Include only combinations the project actually supports.
- Build outputs, installer formats, compression steps, checksum requirements, and executable naming.
- Version sources and whether tags, manifests, changelogs, and packaged metadata must agree.
- Existing CI, branch protection, release policy, code signing, private dependencies, and required secrets.
- Whether releases must be immutable, draft-first, prerelease-capable, or manually approved.

Inspect the project's existing workflows and scripts before replacing them. Preserve working choices and unrelated user changes. Do not infer authorization to push, tag, install dependencies, use secrets, or publish a release merely because the pipeline is being edited.

## Separate Validation from Release

Prefer explicit validation and release paths:

- Pull requests and ordinary branch pushes run tests and non-publishing builds.
- Tags matching the project's release convention run the full build and release path.
- `workflow_dispatch` provides a controlled manual path, with an explicit publish/dry-run input when useful.
- Publication is a separate job that uses `needs` and only runs after every required build succeeds.

Do not publish directly from an untrusted pull request. Keep secrets and write-capable tokens out of jobs that execute untrusted code.

## Design the Build Matrix

Use a matrix only for real platform or architecture variants. Each entry should define its runner, target, build arguments, and expected artifact formats. Use native runners when native SDKs, code signing, or platform packaging are required.

- Set `fail-fast` intentionally. For releases, continuing other builds can expose every platform failure, but also consumes minutes.
- Pin toolchains and action versions according to repository policy; avoid moving branch names.
- Cache dependency-manager directories keyed by lockfiles, not build outputs or secrets.
- Check out with `persist-credentials: false` unless the job genuinely needs Git writes.
- Set least-privilege `permissions` at workflow level, then grant `contents: write` only to the publication job.
- Put a stable `concurrency` group on publication and decide explicitly whether duplicate runs should cancel.

Install only the dependencies needed by each runner. Keep platform setup in named steps so failures are attributable. Use shell settings that fail on the first error where the platform supports them.

## Verify Before Publishing

The workflow should enforce invariants rather than trust successful tool exit codes:

- Version values agree across every authoritative source.
- A release tag matches the packaged version and points to the intended commit.
- Every required artifact exists, is nonempty, and has the expected extension.
- Artifact names encode version and target where collisions are possible.
- Checksums are generated from the final files, not earlier intermediates.
- Tests or packaged smoke checks cover behavior that differs from a source checkout.
- Generated build directories, caches, and local test fixtures are not committed.

Use the smallest deterministic validation script that makes these checks enforceable. Stop publication if an expected artifact is missing or unexpected artifacts would be included.

## Transactional Release Sequence

Use a transaction-like sequence:

1. Build and test all required targets.
2. Upload artifacts with bounded retention.
3. Download and merge them in a clean publication job.
4. Validate the complete asset set and checksums.
5. Create or reuse only an allowed draft release.
6. Upload assets, then publish or mark the release as prerelease.
7. Verify the published result.

Treat release tags as immutable. If code changes after a public tag was created, use a new version rather than moving or force-pushing the old tag. A failed release job can be rerun when builds and artifacts remain valid.

## Diagnose by Failure Boundary

Classify failures before changing the workflow:

- Workflow parsing or expression error: fix syntax and permissions first.
- Dependency, toolchain, or platform setup failure: make the environment explicit and reproducible.
- Compile, test, or package failure: fix the project or build command.
- Artifact upload/download failure: inspect artifact names, retention, permissions, and service status.
- Version or tag mismatch: fix the release process, then use a new version if the tag is public.
- Release API or publication failure: inspect the failed step and resumable draft state.
- Network-only failure after builds succeeded: retry the failed job before changing code.

Do not rewrite a workflow merely to hide a transient infrastructure failure. Do not accept a release because the build matrix passed while the publication job failed.

## Completion Checks

Report the pipeline as complete only when the relevant checks pass:

- Workflow syntax and local build scripts are valid.
- All required matrix jobs succeeded or were intentionally skipped by policy.
- The release job succeeded for the requested release path.
- The tag and artifact version agree and point to the intended revision.
- Every expected asset and checksum is present.
- The release is in the requested state: draft, prerelease, or published.
- Repository changes are limited to the requested pipeline work.

When the user only asks to design or edit the pipeline, stop after implementation and validation; pushing tags, publishing releases, or changing repository settings require separate authorization.
