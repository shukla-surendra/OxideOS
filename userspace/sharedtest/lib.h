/* What libshared.so offers to the test programs. */
#include <pthread.h>

struct shape { const char *name; int (*area)(int, int); };

extern int            constructed;   /* set by the library's constructor */
extern struct shape   shapes[];      /* pointers the dynamic linker fills in */
extern __thread int   per_thread;    /* starts at 7 in every thread */

int   shared_add(int a, int b);
int   next_count(void);              /* 1, 2, 3 ... one counter per process */
char *join(const char *a, const char *b);
int   call_back(int (*f)(int), int x);
int   answer(void);                  /* the program may replace it */
int   ask_answer(void);              /* calls answer() from the library */
