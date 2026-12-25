# Builds the two files of the component that are not in git, from the root of the repository:
#
#   docker build -f home-assistant/Dockerfile -o custom_components/ebo_rs .

FROM node:26-alpine AS card
WORKDIR /src/home-assistant/card
COPY home-assistant/card/package*.json ./
RUN npm ci
COPY home-assistant/card ./
RUN npm run build

# Home Assistant's image is Alpine too, and its C library is musl.
FROM rust:1-alpine AS wheel
RUN apk add --no-cache maturin musl-dev
WORKDIR /src
COPY Cargo.* LICENSE README.md pyproject.toml ./
COPY docs/pypi.md docs/
COPY src src
RUN --mount=type=cache,target=target --mount=type=cache,target=/usr/local/cargo/registry \
  maturin build --release --locked --compatibility musllinux_1_2 --out /wheel

FROM scratch
COPY --from=card /src/custom_components/ebo_rs /
COPY --from=wheel /wheel /
