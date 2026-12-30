# ader.draht.dev

The site is static HTML with an inline SVG and a clipboard button. It needs no package install.
Update the two version references in the HTML when promoting a new release. From the repository
root, run `site/build.sh /tmp/ader-site` and serve only the two output files. The generated
installer pins the workspace version because GitHub Latest excludes prereleases. The original
installer still accepts explicit versions and local release directories.

Publish only after all three archives and their SHA256SUMS are available. Upload the installer
as text/plain and the page as text/html with short cache lifetimes. Verify the live install
with an empty ADER_INSTALL_DIR and check the installed version.
