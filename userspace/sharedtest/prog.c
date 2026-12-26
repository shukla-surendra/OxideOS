/* A program linked against libshared.so. Exits with 40 + its argument count,
 * or with the number of the check that failed. */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include "lib.h"

int answer(void) { return 42; }
static int twice(int x) { return 2 * x; }

static void *thread(void *arg) {
    per_thread += 1;
    *(int *)arg = per_thread;
    return NULL;
}

int main(int argc, char **argv) {
    char text[32];
    int  seen = 0;
    pthread_t t;

    if (constructed != 42)                              return 1;
    if (shared_add(40, 2) != 42)                        return 2;
    if (strcmp(shapes[0].name, "rectangle") != 0)       return 3;
    if (shapes[1].area(6, 4) != 12)                     return 4;
    if (call_back(twice, 5) != 11)                      return 5;
    if (ask_answer() != 42)                             return 6;
    if (strcmp(join("sha", "red"), "shared") != 0)      return 7;
    per_thread = 100;
    if (pthread_create(&t, NULL, thread, &seen) != 0)   return 8;
    pthread_join(t, NULL);
    if (seen != 8 || per_thread != 100)                 return 9;
    if (next_count() != 1 || next_count() != 2)         return 10;
    /* Same libc, same errno and stdio as the library. */
    snprintf(text, sizeof text, "%.3f", 1.0 / 3);
    if (strcmp(text, "0.333") != 0)                     return 11;
    if (fopen("/no/such/file", "r") || errno != ENOENT) return 12;
    return 40 + argc;
}
