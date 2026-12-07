FROM python:3.12-slim

ENV PYTHONUNBUFFERED=1 \
    PIP_NO_CACHE_DIR=1 \
    OMP_NUM_THREADS=2 \
    OPENBLAS_NUM_THREADS=2 \
    TOKENIZERS_PARALLELISM=false \
    TABULARIUM_HOST=0.0.0.0 \
    TABULARIUM_PORT=8742 \
    TABULARIUM_SERVER_DATA_DIR=/var/lib/tabularium

RUN apt-get update && apt-get install -y --no-install-recommends rclone ca-certificates && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY pyproject.toml LICENSE README.md ./
COPY tabularium ./tabularium
RUN pip install ".[server]"

RUN useradd -r -u 10001 -d /var/lib/tabularium tabularium \
    && mkdir -p /var/lib/tabularium \
    && chown -R tabularium:tabularium /var/lib/tabularium

USER tabularium
EXPOSE 8742
VOLUME ["/var/lib/tabularium"]

CMD ["tabularium-server"]
