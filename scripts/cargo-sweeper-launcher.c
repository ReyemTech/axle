#include <limits.h>
#include <libgen.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

int main(int argc, char **argv) {
  if (argc > 1 && strcmp(argv[1], "--installer-child") == 0) {
    if (argc != 4) {
      fputs("usage: axle-cargo-sweeper-launcher --installer-child SCRIPT STATUS_PATH\n", stderr);
      return 2;
    }
    pid_t child = fork();
    if (child < 0) {
      perror("axle-cargo-sweeper-launcher: fork installer");
      return 1;
    }
    if (child == 0) {
      if (setenv("AXLE_CARGO_SWEEPER_LAUNCHD_CHILD", "1", 1) != 0) {
        perror("axle-cargo-sweeper-launcher: set installer environment");
        _exit(1);
      }
      char *arguments[] = {"/bin/bash", argv[2], NULL};
      execv(arguments[0], arguments);
      perror("axle-cargo-sweeper-launcher: exec installer");
      _exit(1);
    }

    int child_status = 0;
    if (waitpid(child, &child_status, 0) < 0) {
      perror("axle-cargo-sweeper-launcher: wait for installer");
      return 1;
    }
    int exit_code = WIFEXITED(child_status) ? WEXITSTATUS(child_status) : 1;
    char status_tmp[PATH_MAX];
    if (snprintf(status_tmp, sizeof(status_tmp), "%s.tmp.%ld", argv[3], (long)getpid()) >=
        (int)sizeof(status_tmp)) {
      fputs("axle-cargo-sweeper-launcher: installer status path is too long\n", stderr);
      return 1;
    }
    FILE *status_file = fopen(status_tmp, "w");
    if (status_file == NULL) {
      perror("axle-cargo-sweeper-launcher: write installer status");
      return 1;
    }
    int write_failed = fprintf(status_file, "%d\n", exit_code) < 0;
    if (fclose(status_file) != 0) {
      write_failed = 1;
    }
    if (write_failed || rename(status_tmp, argv[3]) != 0) {
      perror("axle-cargo-sweeper-launcher: finish installer status");
      (void)unlink(status_tmp);
      return 1;
    }
    return exit_code;
  }

  if (argc > 1 && strcmp(argv[1], "--check-access") == 0) {
    if (argc != 3) {
      fputs("usage: axle-cargo-sweeper-launcher --check-access PATH\n", stderr);
      return 2;
    }
    if (access(argv[2], R_OK | W_OK | X_OK) == 0) {
      return 0;
    }
    perror("axle-cargo-sweeper-launcher: path is not readable, writable, and searchable");
    return 1;
  }

  if (argc > 1 && strcmp(argv[1], "--mkdir") == 0) {
    if (argc < 4 || strcmp(argv[2], "-p") != 0) {
      fputs("usage: axle-cargo-sweeper-launcher --mkdir -p PATH...\n", stderr);
      return 2;
    }
    char **arguments = calloc((size_t)argc, sizeof(char *));
    if (arguments == NULL) {
      perror("axle-cargo-sweeper-launcher: allocate mkdir arguments");
      return 1;
    }
    arguments[0] = "/bin/mkdir";
    for (int index = 2; index < argc; index++) {
      arguments[index - 1] = argv[index];
    }
    execv(arguments[0], arguments);
    perror("axle-cargo-sweeper-launcher: exec /bin/mkdir");
    return 1;
  }

  if (argc > 1 && (argc != 2 || strcmp(argv[1], "--dry-run") != 0)) {
    fputs("usage: axle-cargo-sweeper-launcher [--dry-run]\n", stderr);
    return 2;
  }

  char executable[PATH_MAX];
  if (realpath(argv[0], executable) == NULL) {
    perror("axle-cargo-sweeper-launcher: resolve executable path");
    return 1;
  }

  char *directory = dirname(executable);
  char wrapper[PATH_MAX];
  if (snprintf(wrapper, sizeof(wrapper), "%s/run-sweeper.sh", directory) >=
      (int)sizeof(wrapper)) {
    fputs("axle-cargo-sweeper-launcher: wrapper path is too long\n", stderr);
    return 1;
  }

  char **arguments = calloc((size_t)argc + 2, sizeof(char *));
  if (arguments == NULL) {
    perror("axle-cargo-sweeper-launcher: allocate arguments");
    return 1;
  }
  arguments[0] = "/bin/bash";
  arguments[1] = wrapper;
  for (int index = 1; index < argc; index++) {
    arguments[index + 1] = argv[index];
  }

  execv(arguments[0], arguments);
  perror("axle-cargo-sweeper-launcher: exec /bin/bash");
  return 1;
}
