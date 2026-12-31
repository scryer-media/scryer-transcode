# Changelog

Changes that have landed on `main` and are not in a release yet are listed
under Unreleased. The next release picks them up.

## [Unreleased]

### Tests

- **The disc test bench waits for its navigation job to be taken** before it
  pushes the job's pass. A status sent before the worker took the job could say
  the drive was free, and a `worker_disc` test could then run into its time
  bound.
