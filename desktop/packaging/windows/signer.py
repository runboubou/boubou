"""Public signing policy shared by the Windows packager and the website command."""

# As the Azure portal shows our certificate profile. The EKU is the profile's own and changes only if the profile is
# recreated. Every Public Trust customer of the service also has 1.3.6.1.4.1.311.97.1.0, so that one proves nothing.
SIGNER = {
    "publisher": 'CN="Entropy AI Labs, Inc.", O="Entropy AI Labs, Inc.", L=Dover, S=Delaware, C=US',
    "eku": "1.3.6.1.4.1.311.97.395915312.985088951.526028294.574190804",
    "root_sha256": "5367f20c7ade0e2bca790915056d086b720c33c1fa2a2661acf787e3292e1270",
}
