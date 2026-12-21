#include <limits.h>
#include <libgen.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
  if (argc == 3 && strcmp(argv[1], "--check-access") == 0) {
    if (access(argv[2], R_OK | W_OK | X_OK) == 0) {
      return 0;
    }
    perror("axle-cargo-sweeper-launcher: path is not readable, writable, and searchable");
    return 1;
  }

  if (argc >= 3 && strcmp(argv[1], "--mkdir") == 0) {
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
