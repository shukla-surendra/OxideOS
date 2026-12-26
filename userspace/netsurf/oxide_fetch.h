#ifndef OXIDE_FETCH_H
#define OXIDE_FETCH_H
#include "utils/errors.h"
/** Register the fetcher for http: and https: (instead of libcurl's). */
nserror oxide_fetch_register(void);
/** The URL for what was typed in the address bar: an address, or words to
 * search for. NULL if there is nothing. Free the result. */
char *oxide_address(const char *typed);
#endif
