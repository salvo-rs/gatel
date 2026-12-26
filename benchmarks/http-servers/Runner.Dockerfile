FROM alpine:3.21 AS clock
RUN apk add --no-cache gcc musl-dev
COPY wrk-clock.c /tmp/
RUN gcc -O2 -Wall -Werror -shared -fPIC /tmp/wrk-clock.c -o /wrk-clock.so

# Keep the clock override local to wrk. curl and the container shell still
# see ordinary calendar time. Keep the distribution binary for diagnostics.
FROM alpine:3.21
RUN apk add --no-cache bash curl wrk
COPY --from=clock /wrk-clock.so /usr/local/lib/
RUN printf '%s\n' '#!/bin/sh' 'export LD_PRELOAD=/usr/local/lib/wrk-clock.so' \
    'exec /usr/bin/wrk "$@"' > /usr/local/bin/wrk && chmod +x /usr/local/bin/wrk

WORKDIR /workspace

CMD ["sleep", "infinity"]
