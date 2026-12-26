#ifndef OXIDE_PATH_H
#define OXIDE_PATH_H
#include <libnsfb.h>
#include "netsurf/plot_style.h"
#include "utils/errors.h"
/** Draw a path (see enum path_command) transformed by `m`. */
nserror oxide_plot_path(nsfb_t *nsfb, const plot_style_t *style, const float *p, unsigned n, const float m[6]);
#endif
