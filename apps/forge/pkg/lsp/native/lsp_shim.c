// Language-server processes: posix_spawn into a process group of their own, with three pipes the
// parent reads and writes without blocking. Every call returns a negative errno on failure.
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <spawn.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

// `n` strings, each NUL-terminated, from one buffer; NULL-terminated array, or NULL.
static char **forge_split(const char *buf, size_t len) {
  size_t count = 0;
  for (size_t i = 0; i < len; i++) if (buf[i] == '\0') count++;
  char **out = calloc(count + 1, sizeof(char *));
  if (out == NULL) return NULL;
  size_t at = 0, n = 0;
  for (size_t i = 0; i < len; i++) {
    if (buf[i] == '\0') {
      out[n++] = (char *)buf + at;
      at = i + 1;
    }
  }
  return out;
}

static int forge_parent_end(int fd) {
  int flags = fcntl(fd, F_GETFL);
  if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK) < 0) return -errno;
  if (fcntl(fd, F_SETFD, FD_CLOEXEC) < 0) return -errno;
  return 0;
}

// `argv` and `envp` are NUL-separated strings, the program first; `cwd` NUL-terminated. On
// success the pid, which is also the group id, and `fds` holds stdin's write end, stdout's and
// stderr's read ends.
int32_t forge_lsp_spawn(const char *argv, size_t argv_len, const char *envp, size_t env_len, const char *cwd, size_t cwd_len, int32_t *fds, size_t fds_len) {
  if (fds_len < 3 || argv_len == 0 || cwd_len == 0 || cwd[cwd_len - 1] != '\0') return -EINVAL;
  char **args = forge_split(argv, argv_len);
  char **env = forge_split(envp, env_len);
  int in[2] = {-1, -1}, out[2] = {-1, -1}, err[2] = {-1, -1};
  int result = -ENOMEM;
  posix_spawn_file_actions_t actions;
  posix_spawnattr_t attrs;
  bool have_actions = false, have_attrs = false;
  if (args == NULL || env == NULL || args[0] == NULL) goto done;
  if (pipe(in) < 0 || pipe(out) < 0 || pipe(err) < 0) {
    result = -errno;
    goto done;
  }
  if ((result = -posix_spawn_file_actions_init(&actions)) != 0) goto done;
  have_actions = true;
  if ((result = -posix_spawnattr_init(&attrs)) != 0) goto done;
  have_attrs = true;
  posix_spawn_file_actions_adddup2(&actions, in[0], 0);
  posix_spawn_file_actions_adddup2(&actions, out[1], 1);
  posix_spawn_file_actions_adddup2(&actions, err[1], 2);
  int ends[6] = {in[0], in[1], out[0], out[1], err[0], err[1]};
  for (int i = 0; i < 6; i++) posix_spawn_file_actions_addclose(&actions, ends[i]);
  posix_spawn_file_actions_addchdir_np(&actions, cwd);
  sigset_t none, all;
  sigemptyset(&none);
  sigfillset(&all);
  posix_spawnattr_setsigmask(&attrs, &none);
  posix_spawnattr_setsigdefault(&attrs, &all);
  posix_spawnattr_setpgroup(&attrs, 0);
  posix_spawnattr_setflags(&attrs, POSIX_SPAWN_SETPGROUP | POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_SETSIGDEF);
  pid_t pid = 0;
  int spawned = posix_spawn(&pid, args[0], &actions, &attrs, args, env);
  if (spawned != 0) {
    result = -spawned;
    goto done;
  }
  close(in[0]);
  close(out[1]);
  close(err[1]);
  in[0] = out[1] = err[1] = -1;
  int bad = 0;
  if ((bad = forge_parent_end(in[1])) != 0 || (bad = forge_parent_end(out[0])) != 0 || (bad = forge_parent_end(err[0])) != 0) {
    kill(-pid, SIGKILL);
    kill(pid, SIGKILL);
    waitpid(pid, NULL, 0);
    result = bad;
    goto done;
  }
  fds[0] = in[1];
  fds[1] = out[0];
  fds[2] = err[0];
  in[1] = out[0] = err[0] = -1;
  result = (int32_t)pid;
done:
  for (int i = 0; i < 2; i++) {
    if (in[i] >= 0) close(in[i]);
    if (out[i] >= 0) close(out[i]);
    if (err[i] >= 0) close(err[i]);
  }
  if (have_actions) posix_spawn_file_actions_destroy(&actions);
  if (have_attrs) posix_spawnattr_destroy(&attrs);
  free(args);
  free(env);
  return result;
}

// Bytes read, 0 at end of stream, -EAGAIN when nothing is there yet.
int64_t forge_lsp_read(int32_t fd, uint8_t *buf, size_t cap) {
  for (;;) {
    ssize_t n = read(fd, buf, cap);
    if (n >= 0) return n;
    if (errno != EINTR) return -errno;
  }
}

// Bytes written, -EAGAIN when the pipe is full.
int64_t forge_lsp_write(int32_t fd, const uint8_t *buf, size_t len) {
  for (;;) {
    ssize_t n = write(fd, buf, len);
    if (n >= 0) return n;
    if (errno != EINTR) return -errno;
  }
}

void forge_lsp_close(int32_t fd) {
  if (fd >= 0) close(fd);
}

// -1 while the leader runs; its exit code, or 128 + the signal; -2 when it is not ours to wait on.
int32_t forge_lsp_reap(int32_t pid) {
  int status = 0;
  for (;;) {
    pid_t got = waitpid(pid, &status, WNOHANG);
    if (got == 0) return -1;
    if (got < 0) {
      if (errno == EINTR) continue;
      return -2;
    }
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    if (WIFSIGNALED(status)) return 128 + WTERMSIG(status);
    return -1;
  }
}

// The whole group, then the leader itself, which a group kill misses once it left the group.
void forge_lsp_signal(int32_t pid, int32_t sig, bool leader) {
  if (pid <= 0) return;
  kill(-pid, sig);
  if (leader) kill(pid, sig);
}

// `kill(-pgid, 0)`; a group that holds only zombies still answers.
bool forge_lsp_group_alive(int32_t pid) { return pid > 0 && kill(-pid, 0) == 0; }
