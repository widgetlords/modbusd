FROM --platform=$BUILDPLATFORM rust:1.93
RUN apt-get update && apt-get install -y lld
WORKDIR /root
COPY target.sh .
ARG TARGETARCH
RUN rustup target add "$(./target.sh ${TARGETARCH})"
COPY . .
RUN cargo build --release --target "$(./target.sh ${TARGETARCH})" --config "target.$(./target.sh ${TARGETARCH}).linker = \"lld\""
RUN cp "target/$(./target.sh $TARGETARCH)/release/modbusd" .

FROM scratch
LABEL org.opencontainers.image.source=https://github.com/widgetlords/modbusd
COPY --from=0 /root/modbusd .
ENTRYPOINT [ "/modbusd" ]