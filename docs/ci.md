# In CI

The scan needs the Odoo sources your modules build on. A shallow sparse clone into a hidden
directory is enough, and module discovery skips hidden directories. Leaving out translations,
static assets and tests makes it about 20 MB instead of 190 MB, with the same index. On GitHub, `--format github`
annotates the pull request, with no need for the Advanced Security that SARIF upload requires on a
private repository:

```yaml
- uses: actions/checkout@v7
- uses: actions/checkout@v7
  with:
    repository: odoo/odoo
    ref: "18.0"
    path: .odoo
    fetch-depth: 1
    filter: blob:none
    sparse-checkout-cone-mode: false
    sparse-checkout: |
      /addons/
      /odoo/addons/
      !**/i18n/
      !**/static/
      !**/tests/
    persist-credentials: false
- uses: astral-sh/setup-uv@v10
- run: uvx --from odooscan oscn check --no-cache --addons-path .odoo --format github
```

On GitLab, `--format gitlab` writes a Code Quality report for the merge request:

```yaml
odooscan:
  image: python:3.13
  script:
    - git clone --depth 1 --branch 18.0 --filter=blob:none --no-checkout https://github.com/odoo/odoo .odoo
    - git -C .odoo sparse-checkout set --no-cone '/addons/' '/odoo/addons/' '!**/i18n/' '!**/static/' '!**/tests/'
    - git -C .odoo checkout 18.0
    - pip install odooscan
    - oscn check --no-cache --addons-path .odoo --format gitlab > gl-code-quality-report.json
  artifacts:
    when: always
    reports:
      codequality: gl-code-quality-report.json
```

`--format junit` writes a JUnit report instead, which GitLab shows in the merge request's test
summary when the job lists the file under `artifacts:reports:junit`. Each finding is a failing test
case whose class is its rule, such as `OD203 unresolved-field-path`, and whose name is its file and
message, without the line, so that the summary tells a new finding from one that moved; a repeat of
a message in the same file gets a number, such as `(2)`. Each selected rule without a finding is a
passing case named `no findings`.

The examples on this page pass `--no-cache`, as a runner that starts from an empty disk has no facts
of an earlier run to read and would write them for nothing. On a runner that keeps its disk and its
checkout directory, leave it out: a run then parses little more than the files that changed, as
[Cache](configuration.md#cache) describes. Facts are kept per module directory, so a job that checks
out to a new one each time parses everything again. Do not restore the cache from a job that runs
code you do not trust, such as one on a fork's pull request, since whoever writes it can hide
findings.

To report only what a pull request changes, as [Checking what a branch
changes](baseline.md#checking-what-a-branch-changes) describes, check out the full history so that
git finds the merge base, and pass the target branch to `--since`:

```yaml
- uses: actions/checkout@v7
  with:
    fetch-depth: 0
    persist-credentials: false
# The Odoo checkout as above.
- uses: astral-sh/setup-uv@v10
- if: github.event_name == 'pull_request'
  env:
    BASE_REF: ${{ github.base_ref }}
  run: uvx --from odooscan oscn check --no-cache --addons-path .odoo --format github --since "origin/$BASE_REF"
```

On GitLab, in a merge request pipeline, fetch the target branch first:

```yaml
odooscan:
  image: python:3.13
  variables:
    GIT_DEPTH: 0
  rules:
    - if: $CI_PIPELINE_SOURCE == "merge_request_event"
  script:
    - git fetch origin "$CI_MERGE_REQUEST_TARGET_BRANCH_NAME"
    # The Odoo checkout and install as above.
    - oscn check --no-cache --addons-path .odoo --format gitlab --since "origin/$CI_MERGE_REQUEST_TARGET_BRANCH_NAME" > gl-code-quality-report.json
  artifacts:
    when: always
    reports:
      codequality: gl-code-quality-report.json
```

Pin `odooscan` to a version, and the actions to commit SHAs, in a real pipeline.
