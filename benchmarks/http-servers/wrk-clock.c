// wrk 4.2.0 measures elapsed microseconds with gettimeofday and unsigned
// subtraction. A wall-clock adjustment backwards overflows its histogram.
// Interpose only in the wrk process. The event loop uses the same time base.
#include <sys/time.h>
#include <time.h>
#include <stdlib.h>

int gettimeofday(struct timeval *tv, void *tz) {
    (void)tz;
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0)
        abort();
    tv->tv_sec = ts.tv_sec;
    tv->tv_usec = ts.tv_nsec / 1000;
    return 0;
}
