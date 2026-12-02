// Test table for lib/aml: sleep states, devices and ids, methods,
// control flow, packages, strings, _OSI and Notify. Compiled with iasl
// (a dev tool) into power.aml; the tests load it on a simulated machine.
DefinitionBlock ("", "DSDT", 2, "ATRIUM", "POWER", 1)
{
    Name (_S5, Package (0x04) { 0x05, 0x05, Zero, Zero })
    Name (_S3, Package () { One, 0x03 })
    Name (OSYS, Zero)

    Method (_PIC, 1) { Store (Arg0, PICM) }
    Name (PICM, Zero)

    Scope (_SB)
    {
        Method (_INI, 0)
        {
            If (_OSI ("Windows 2015")) { Store (2015, OSYS) }
            ElseIf (_OSI ("Windows 2009")) { Store (2009, OSYS) }
        }
        Device (PWRB) { Name (_HID, EisaId ("PNP0C0C")) }
        Device (SLPB) { Name (_HID, EisaId ("PNP0C0E")) Method (_STA, 0) { Return (Zero) } }
        Device (HIDS) { Name (_HID, "ATRM0001") Name (_CID, Package () { EisaId ("PNP0C0D"), "XYZ0001" }) }
        Device (CNT)
        {
            Name (_HID, "ATRM0002")
            Name (COUN, Zero)
            Method (_INI, 0) { Increment (COUN) }
        }
    }

    // Arithmetic, locals, loops and early returns.
    Method (SUMN, 1)
    {
        Store (Zero, Local0)
        Store (One, Local1)
        While (LLessEqual (Local1, Arg0))
        {
            Add (Local0, Local1, Local0)
            Increment (Local1)
            If (LGreater (Local0, 1000)) { Return (Ones) }
        }
        Return (Local0)
    }

    Method (BITS, 2) { Return (Or (ShiftLeft (Arg0, 4), And (Arg1, 0x0F))) }
    Method (DIVI, 2) { Divide (Arg0, Arg1, Local1, Local0) Return (Or (ShiftLeft (Local0, 8), Local1)) }
    Method (NEST, 1) { If (LEqual (Arg0, Zero)) { Return (Zero) } Return (Add (Arg0, NEST (Subtract (Arg0, One)))) }
    Method (BRK, 0)
    {
        Store (Zero, Local0)
        While (One)
        {
            Increment (Local0)
            If (LLess (Local0, 3)) { Continue }
            Break
        }
        Return (Local0)
    }

    // Packages, Index/DerefOf, SizeOf, strings.
    Name (TBL, Package () { 0x10, 0x20, 0x30, Package () { "inner", 7 } })
    Method (PKG, 1) { Return (DerefOf (Index (TBL, Arg0))) }
    Method (PSET, 2) { Store (Arg1, Index (TBL, Arg0)) Return (DerefOf (Index (TBL, Arg0))) }
    Method (SIZE, 0) { Store ("hello", Local2) Return (Add (SizeOf (TBL), SizeOf (Local2))) }
    Method (STRS, 0) { Return (Concatenate ("lid ", "open")) }
    Method (HEXS, 1) { Return (ToHexString (Arg0)) }
    Method (MTCH, 0) { Return (Match (Package () { 1, 5, 9, 12 }, MGT, 6, MTR, 0, 0)) }
    Method (TYPE, 0) { Return (ObjectType (TBL)) }

    // A method that notifies, as a GPE handler would.
    Method (\_GPE._L1D, 0) { Notify (\_SB.PWRB, 0x80) }

    // CondRefOf on a name that may not exist.
    Method (HAS, 0)
    {
        Store (Zero, Local0)
        If (CondRefOf (\_SB.PWRB)) { Add (Local0, 1, Local0) }
        If (CondRefOf (\_SB.NOPE)) { Add (Local0, 2, Local0) }
        Return (Local0)
    }
}
