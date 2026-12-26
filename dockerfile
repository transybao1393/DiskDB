# Use a minimal base image
FROM debian:bullseye-slim

# Install necessary build tools and libraries
RUN apt-get update && apt-get install -y \
    build-essential \
    pkg-config \
    libssl-dev \
    cmake \
    clang \
    llvm \
    libsnappy-dev \
    liblz4-dev \
    libzstd-dev \
    curl \
    python3 \
    python3-pip \
    && rm -rf /var/lib/apt/lists/*

# Install Rust and Cargo
RUN curl https://sh.rustup.rs -sSf | sh -s -- -y
ENV PATH=/root/.cargo/bin:$PATH

# Set the working directory inside the container
WORKDIR /app

# Copy the source code to the container
COPY . .

# Ensure the RocksDB directory does not already exist
RUN rm -rf /app/diskdb

# Build the project
RUN cargo build --release --bin diskdb

# Copy the compiled binary from the release folder to the container
RUN cp target/release/diskdb /app/

# Ensure the binary has execute permissions
RUN chmod +x /app/diskdb

# Listen on all interfaces so the published port is reachable from the host.
# On a non-loopback address the server refuses to start without a password
# (protected mode), and this image deliberately contains none. Supply one when
# the container is started:
#   docker run -e DISKDB_PASSWORD ...                      (taken from your shell)
#   docker run -e DISKDB_PASSWORD_FILE=/run/secrets/... ...  (a mounted secret)
# Without TLS the password crosses the network in clear text: publish the port
# only to trusted networks.
ENV DISKDB_BIND=0.0.0.0

# Expose port 6380 for testing
EXPOSE 6380

# Set the entrypoint to run the binary
CMD ["/app/diskdb"]