/* What compiled code takes for granted: data, stack, arguments, floating point. */
#include "oxide.h"

static int zeros[5000], numbers[] = { 3, 1, 4, 1, 5, 9, 2, 6 };
static const char *const words[] = { "one", "two", "three" };
struct big { long v[12]; };

__attribute__((noinline)) static struct big twice(struct big b) { for (int i = 0; i < 12; i++) b.v[i] *= 2; return b; }
__attribute__((noinline)) static double add(int n, ...)
{
    va_list a; double sum = 0;
    va_start(a, n);
    while (n--) { sum += va_arg(a, int); sum += va_arg(a, double); }
    va_end(a);
    return sum;
}
__attribute__((noinline)) static long ackermann(long m, long n) { return !m ? n + 1 : ackermann(m - 1, n ? ackermann(m, n - 1) : 1); }
static int up(const int *a, const int *b) { return *a - *b; }
static int down(const int *a, const int *b) { return *b - *a; }
static void sort(int *v, int n, int (*order)(const int *, const int *))
{
    for (int i = 1; i < n; i++) for (int j = i; j && order(&v[j - 1], &v[j]) > 0; j--) { int t = v[j]; v[j] = v[j - 1]; v[j - 1] = t; }
}

int main(int argc, char **argv)
{
    EQUAL(argc, 1);
    CHECK(argv[0] && argv[0][0] && !argv[1]);
    EQUAL((ulong)__builtin_frame_address(0) % 16, 0);
    long sum = 0;
    for (int i = 0; i < 5000; i++) sum |= zeros[i];
    EQUAL(sum, 0);
    CHECK(words[2][4] == 'e' && !words[2][5]);
    sort(numbers, 8, up);   CHECK(numbers[0] == 1 && numbers[7] == 9);
    sort(numbers, 8, down); CHECK(numbers[0] == 9 && numbers[7] == 1);

    struct big b;
    for (int i = 0; i < 12; i++) b.v[i] = i;
    b = twice(twice(b));
    EQUAL(b.v[11], 44);
    CHECK(add(3, 1, 0.5, 2, 0.25, 3, 0.125) == 6.875);
    EQUAL(ackermann(2, 300), 603);

    /* pi, and e by a series: many roundings, one right result */
    double pi = 0, e = 1, term = 1;
    for (int i = 0; i < 200000; i++) pi += (i % 2 ? -4.0 : 4.0) / (2 * i + 1);
    for (int i = 1; i < 30; i++) e += term /= i;
    EQUAL(pi * 1e5, 314158);
    EQUAL(e * 1e12, 2718281828459);
    EQUAL(__builtin_sqrt(2.0) * 1e12, 1414213562373);
    volatile float third = 1.0f / 3; EQUAL(third * 1e6f, 333333);
    volatile double huge = 1e308; huge *= 10; CHECK(huge > 1.7e308 && huge - huge != huge - huge);

    uint32x4_t v = { 1, 2, 3, 4 };
    for (int i = 0; i < 10; i++) v = vmlaq_n_u32(vextq_u32(v, v, 1), v, 3);
    uint32_t w[4] = { 1, 2, 3, 4 };
    for (int i = 0; i < 10; i++) { uint32_t o[4]; for (int j = 0; j < 4; j++) o[j] = w[(j + 1) % 4] + 3 * w[j]; for (int j = 0; j < 4; j++) w[j] = o[j]; }
    CHECK(vgetq_lane_u32(v, 0) == w[0] && vgetq_lane_u32(v, 3) == w[3]);
    unsigned __int128 wide = (unsigned __int128)0xFFFFFFFFFFFFFFFF * 0xFFFFFFFFFFFFFFFF;
    CHECK((ulong)(wide >> 64) == 0xFFFFFFFFFFFFFFFE && (ulong)wide == 1);
    return 0;
}
