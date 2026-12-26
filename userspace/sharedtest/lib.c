/* libshared.so: one of each thing the dynamic linker has to get right. */
#include <stdlib.h>
#include <string.h>
#include "lib.h"

int constructed;
__attribute__((constructor)) static void init(void) { constructed += 41 + constructed + 1; }

static int rectangle(int w, int h) { return w * h; }
static int triangle(int w, int h)  { return w * h / 2; }
struct shape shapes[] = { { "rectangle", rectangle }, { "triangle", triangle } };

__thread int per_thread = 7;

/* Large enough to need pages of its own that are not in the file. */
static int counters[20000];

int shared_add(int a, int b) { return a + b; }
int next_count(void) { return ++counters[19999]; }
int call_back(int (*f)(int), int x) { return f(x) + 1; }
int answer(void) { return 1; }
int ask_answer(void) { return answer(); }

char *join(const char *a, const char *b) {
    char *s = malloc(strlen(a) + strlen(b) + 1);
    return s ? strcat(strcpy(s, a), b) : NULL;
}
