.PHONY: build install initramfs run test-qemu clean

SERVICE_FILES := $(wildcard qemu/rootfs/etc/buginit/*.service)

build:
	cargo build --release --target x86_64-unknown-linux-musl

install: build
	cp target/x86_64-unknown-linux-musl/release/buginit qemu/rootfs/bin/buginit

initramfs: install $(SERVICE_FILES)
	./qemu/build-initramfs.sh

run: initramfs
	qemu-system-x86_64 \
		-enable-kvm \
		-m 1024 \
		-smp 2 \
		-kernel qemu/vmlinuz \
		-initrd qemu/initramfs.cpio.gz \
		-append "console=ttyS0 rdinit=/init" \
		-serial stdio 

# Run the supervision scenarios, or only some: make test-qemu SCENARIO="05 09"
# Without KVM: make test-qemu QEMU_ACCEL=tcg
test-qemu: install
	python3 qemu/tests/run.py $(SCENARIO)

clean:
	cargo clean
	rm -f qemu/rootfs/bin/buginit
	rm -f qemu/initramfs.cpio.gz
