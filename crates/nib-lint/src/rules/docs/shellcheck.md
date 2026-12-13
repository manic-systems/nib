ShellCheck reports SC2154 for an unassigned variable. Check the spelling
of output names such as `$out`. Variables set in earlier phases may
also appear unassigned.

Use `# shellcheck disable=SC2154` above a command to suppress that check.
