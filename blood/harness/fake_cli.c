/* Stands in for gh, glab, and curl: the nth call answers with the nth reply in $FAKE_REPLIES. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/* Logged where set, since babysit keeps them from the CLIs. */
static const char *const FORCING[] = {"CLICOLOR_FORCE", "GH_FORCE_TTY"};

enum { MISSING_REPLY = 99, UNAVAILABLE = 98, PATH_SIZE = 4096 };

static int copy(const char *path, FILE *to) {
    FILE *from = fopen(path, "rb");
    if (!from) return 0;
    char chunk[65536];
    size_t got;
    while ((got = fread(chunk, 1, sizeof chunk, from)) > 0) fwrite(chunk, 1, got, to);
    fclose(from);
    return 1;
}

static int number_in(const char *path) {
    int number = 0;
    FILE *file = fopen(path, "r");
    if (!file) return 0;
    if (fscanf(file, "%d", &number) != 1) number = 0;
    fclose(file);
    return number;
}

int main(int argc, char **argv) {
    const char *dir = getenv("FAKE_REPLIES");
    if (!dir) return UNAVAILABLE;
    char path[PATH_SIZE];

    snprintf(path, sizeof path, "%s/count", dir);
    int call = number_in(path) + 1;
    FILE *count = fopen(path, "w");
    if (!count) return UNAVAILABLE;
    fprintf(count, "%d", call);
    fclose(count);

    snprintf(path, sizeof path, "%s/calls", dir);
    FILE *calls = fopen(path, "a");
    if (!calls) return UNAVAILABLE;
    const char *name = strrchr(argv[0], '/');
    fputs(name ? name + 1 : argv[0], calls);
    for (int i = 1; i < argc; i++) fprintf(calls, "\x1f%s", argv[i]);
    for (size_t i = 0; i < sizeof FORCING / sizeof *FORCING; i++)
        if (getenv(FORCING[i])) fprintf(calls, "\x1f%s is set", FORCING[i]);
    fputs("\x1e\n", calls);
    fclose(calls);

    snprintf(path, sizeof path, "%s/%d.code", dir, call);
    int code = number_in(path);
    snprintf(path, sizeof path, "%s/%d.orphaned", dir, call);
    if (access(path, F_OK) == 0) {
        pid_t child = fork();
        if (child < 0) return UNAVAILABLE;
        if (child > 0) return code;
    }
    snprintf(path, sizeof path, "%s/%d.delay", dir, call);
    int delay = number_in(path);
    if (delay) sleep((unsigned)delay);
    snprintf(path, sizeof path, "%s/%d.out", dir, call);
    if (!copy(path, stdout)) return MISSING_REPLY;
    snprintf(path, sizeof path, "%s/%d.err", dir, call);
    copy(path, stderr);
    return code;
}
