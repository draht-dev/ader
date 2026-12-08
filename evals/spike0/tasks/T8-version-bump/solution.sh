sed -i 's/"version": "1.4.2"/"version": "1.5.0"/' package.json
sed -i 's/1.4.2/1.5.0/' src/version.ts
sed -i 's/^Current version: 1.4.2$/Current version: 1.5.0/' docs/README.md
sed -i 's/^## 1.4.2$/## 1.5.0\n\n- Release 1.5.0.\n\n## 1.4.2/' CHANGELOG.md
