# Builds the two files of the component that are not in git, from the root of the repository:
#
#   docker build -f home-assistant/Dockerfile -o custom_components/ebo_rs .

FROM node:26-alpine AS card
WORKDIR /src/home-assistant/card
COPY home-assistant/card/package*.json ./
RUN npm ci
COPY home-assistant/card ./
RUN npm run build

FROM rust:1-alpine AS program
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.* ./
COPY src src
RUN --mount=type=cache,target=target --mount=type=cache,target=/usr/local/cargo/registry \
  cargo build --release --locked && install -D target/release/ebo "/program/ebo-$(uname -m)"

FROM scratch
COPY --from=card /src/custom_components/ebo_rs /
COPY --from=program /program /
