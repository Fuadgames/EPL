# Stage 1: Build Vite React frontend
FROM node:22-alpine AS frontend-builder
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY index.html tsconfig.json vite.config.ts ./
COPY public ./public
COPY src ./src
RUN npm run build

# Stage 2: Build Rust standalone backend (`epl-server`)
FROM rust:bookworm AS rust-builder
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY backend ./backend
COPY api ./api
COPY public ./public
RUN cargo build --release --bin epl-server

# Stage 3: Minimal production runtime image
FROM debian:bookworm-slim
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=frontend-builder /app/dist ./dist
COPY --from=rust-builder /app/target/release/epl-server ./epl-server
COPY public ./public
COPY firebase-applet-config.json .env.example ./
ENV PORT=3000
ENV RUST_LOG=info
ENV APP_URL=https://epl-eta.vercel.app
EXPOSE 3000
CMD ["./epl-server"]
