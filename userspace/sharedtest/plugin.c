/* libplugin.so: opened while the program runs; itself needs libshared.so. */
#include "lib.h"

int plugin_count(void) { return next_count(); }
int plugin_area(int w, int h) { return shapes[1].area(w, h); }
