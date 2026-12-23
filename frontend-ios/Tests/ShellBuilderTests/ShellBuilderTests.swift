import Foundation
import Testing
@testable import ShellBuilder

@Suite("ShellBuilder Core Tests")
struct ShellBuilderTests {
    @Test("DER entitlements encoder produces Apple APPLICATION[16] structure")
    func derEntitlementsFormat() {
        let der = MachOAdHocSigner.encodeDEREntitlements(MachOAdHocSigner.increasedMemoryEntitlements)
        #expect(der.first == 0x70) // APPLICATION 16 constructed
        let keyBytes = Data("com.apple.developer.kernel.increased-memory-limit".utf8)
        #expect(der.range(of: keyBytes) != nil)
    }

    @Test("MachOAdHocSigner signs a minimal 64-bit Mach-O with Increased Memory Limit")
    func signsMinimalMachO() throws {
        // Construct a minimal 64-bit Mach-O with __TEXT, __LINKEDIT, and LC_CODE_SIGNATURE
        var macho = Data(count: 0x4000)
        func putU32(_ v: UInt32, at off: Int) {
            var le = v.littleEndian
            withUnsafeBytes(of: &le) { macho.replaceSubrange(off..<(off + 4), with: $0) }
        }
        func putU64(_ v: UInt64, at off: Int) {
            var le = v.littleEndian
            withUnsafeBytes(of: &le) { macho.replaceSubrange(off..<(off + 8), with: $0) }
        }
        func putName(_ s: String, at off: Int) {
            let b = Array(s.utf8)
            macho.replaceSubrange(off..<(off + b.count), with: b)
        }

        // mach_header_64
        putU32(0xFEED_FACF, at: 0)
        putU32(0x0100_000C, at: 4)
        putU32(0, at: 8)
        putU32(2, at: 12) // MH_EXECUTE
        putU32(3, at: 16) // ncmds
        putU32(72 + 72 + 16, at: 20) // sizeofcmds
        putU32(0, at: 24)
        putU32(0, at: 28)

        // __TEXT (offset 32, size 72)
        putU32(0x19, at: 32)
        putU32(72, at: 36)
        putName("__TEXT", at: 40)
        putU64(0x1_0000_0000, at: 56) // vmaddr
        putU64(0x4000, at: 64)        // vmsize
        putU64(0, at: 72)             // fileoff
        putU64(0x4000, at: 80)        // filesize

        // __LINKEDIT (offset 104, size 72)
        putU32(0x19, at: 104)
        putU32(72, at: 108)
        putName("__LINKEDIT", at: 112)
        putU64(0x1_0000_4000, at: 128)
        putU64(0x4000, at: 136)
        putU64(0x4000, at: 144)
        putU64(0, at: 152)

        // LC_CODE_SIGNATURE (offset 176, size 16)
        putU32(0x1D, at: 176)
        putU32(16, at: 180)
        putU32(0x4000, at: 184) // dataoff
        putU32(0, at: 188)      // datasize

        let signed = try MachOAdHocSigner.sign(
            data: macho,
            identifier: "org.nxnative.shell",
            entitlements: MachOAdHocSigner.increasedMemoryEntitlements
        )
        #expect(signed.signatureBytes > 128)
        #expect(signed.data.count >= 0x4000 + signed.signatureBytes)
        let entStr = Data("com.apple.developer.kernel.increased-memory-limit".utf8)
        #expect(signed.data.range(of: entStr) != nil)
    }

    @Test("IPAPackager identifies Mach-O executable entries and writes valid ZIP")
    func ipaPackagerWritesValidZip() throws {
        #expect(IPAPackager.isMachOExecutableEntry(relativePath: "Payload/DmShell.app/DmShell"))
        #expect(IPAPackager.isMachOExecutableEntry(relativePath: "Payload/DmShell.app/Frameworks/DmGame010015100B514000.framework/DmGame010015100B514000"))
        #expect(!IPAPackager.isMachOExecutableEntry(relativePath: "Payload/DmShell.app/Info.plist"))

        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent("ipa-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmp) }
        try FileManager.default.createDirectory(at: tmp, withIntermediateDirectories: true)

        let sample = tmp.appendingPathComponent("hello.txt")
        try Data("hello ios builder".utf8).write(to: sample)

        let zipURL = tmp.appendingPathComponent("out.ipa")
        try IPAPackager.writeStoreZIP(
            entries: [("Payload/DmShell.app/DmShell", sample, true)],
            to: zipURL
        )

        let data = try Data(contentsOf: zipURL)
        // ZIP local file header magic PK\x03\x04 and EOCD magic PK\x05\x06
        #expect(data.prefix(4) == Data([0x50, 0x4B, 0x03, 0x04]))
        #expect(data.range(of: Data([0x50, 0x4B, 0x05, 0x06])) != nil)
    }

    @Test("MetalShaderPrewarmer reads DMROMFS1 .metal entries")
    func readsDmRomfs1MetalEntries() throws {
        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent("romfs-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmp) }
        try FileManager.default.createDirectory(at: tmp, withIntermediateDirectories: true)

        let imgURL = tmp.appendingPathComponent("b-test.img")
        let src = Data("#include <metal_stdlib>\n".utf8)
        let name = Data("abcd_b.metal".utf8)

        var img = Data()
        func putU64(_ v: UInt64) { var le = v.littleEndian; withUnsafeBytes(of: &le) { img.append(contentsOf: $0) } }
        func putU32(_ v: UInt32) { var le = v.littleEndian; withUnsafeBytes(of: &le) { img.append(contentsOf: $0) } }
        func putU16(_ v: UInt16) { var le = v.littleEndian; withUnsafeBytes(of: &le) { img.append(contentsOf: $0) } }

        let indexOff = UInt64(32 + src.count)
        let indexLen = UInt64(2 * 24 + name.count)
        img.append(contentsOf: "DMROMFS1".utf8)
        putU64(indexOff)
        putU64(indexLen)
        putU64(2) // root + 1 file
        img.append(src)
        // Entry 0 (root dir)
        putU64(1); putU64(1); putU32(0); putU16(0); img.append(1); img.append(0)
        // Entry 1 (file)
        putU64(32); putU64(UInt64(src.count)); putU32(0); putU16(UInt16(name.count)); img.append(0); img.append(0)
        img.append(name)

        try img.write(to: imgURL)
        let entries = MetalShaderPrewarmer.readMetalEntries(from: imgURL)
        #expect(entries?.count == 1)
        #expect(entries?.first?.name == "abcd_b.metal")
        #expect(entries?.first?.source == "#include <metal_stdlib>\n")
    }
}
