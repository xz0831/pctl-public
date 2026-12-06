"""Check the explicit ZIP probe's path boundary without extracting or executing a package."""
import io
import stat
import unittest
import zipfile
import os
import pathlib
import shutil
import subprocess
import suite_harness
from distribution_msg_probe import package_root


def archive(extra=(), missing=False):
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, 'w') as result:
        for name in ('bin/pctl', 'install.sh', 'SKILL.md', 'BUILDINFO.txt', 'SHA256SUMS'):
            if not (missing and name == 'install.sh'):
                result.writestr('package/' + name, 'fixture')
        for name in extra:
            result.writestr(name, 'fixture')
    return zipfile.ZipFile(buffer)


class DistributionArchive(unittest.TestCase):
    def test_binary_archives_ship_the_linkable_plugin_with_checksums(self):
        source = pathlib.Path(__file__).resolve().parents[1]
        root = pathlib.Path(suite_harness.mkdtemp(prefix='binary-archive-'))
        home = root / 'home'
        home.mkdir()
        repo = root / 'source'
        repo.mkdir()
        for name in ['Cargo.toml', 'LICENSE', 'THIRD_PARTY_NOTICES.txt', 'SKILL.md',
                     'packaging/QUICKSTART.md', 'packaging/install.sh', 'packaging/pctl.env.example',
                     'scripts/package.sh', 'scripts/smoke.sh', 'plugin/pctl/herdr-plugin.toml']:
            target = repo / name
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source / name, target)
        bindir = root / 'bin'
        bindir.mkdir()
        cargo = bindir / 'cargo'
        cargo.write_text('#!/bin/bash\nset -eu\nfor arg; do target=$arg; done\nmkdir -p "target/$target/release"\nprintf "#!/bin/sh\\necho pctl-fixture\\n" > "target/$target/release/pctl"\n')
        cargo.chmod(0o700)
        env = dict(os.environ, HOME=str(home), XDG_STATE_HOME=str(root / 'state'),
                   XDG_CONFIG_HOME=str(root / 'config'), PATH=str(bindir)+':'+os.environ['PATH'])
        for key in ['GIT_DIR', 'GIT_COMMON_DIR', 'GIT_WORK_TREE']: env.pop(key, None)
        def run(*args):
            child = suite_harness.Popen(args, env=env, cwd=repo, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            out, err = child.communicate(timeout=60)
            self.assertEqual(child.returncode, 0, (args, out, err))
            return out
        run('git', 'init', '-q')
        run('git', 'add', '.')
        run('git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', 'commit', '-qm', 'fixture')
        for target in ['aarch64-apple-darwin', 'x86_64-unknown-linux-musl', 'aarch64-unknown-linux-musl']:
            run('bash', 'scripts/package.sh', target)
            archive_path = next((repo / 'dist').glob('*-' + target + '.zip'))
            with zipfile.ZipFile(archive_path) as package:
                name = package_root(package)
                plugin = 'plugin/pctl/herdr-plugin.toml'
                self.assertEqual(package.read(name + '/' + plugin), (source / plugin).read_bytes())
                checksums = package.read(name + '/SHA256SUMS').decode()
                self.assertIn('  ' + plugin + '\n', checksums)

    def test_single_root(self):
        with archive() as package:
            self.assertEqual(package_root(package), 'package')

    def test_rejects_paths_outside_the_package_and_missing_installer(self):
        for name in ('/absolute', '../escape', 'package/../escape', 'other/file',
                     'loose-file', 'package/./file', 'package\\file'):
            with self.subTest(name=name), archive([name]) as package:
                with self.assertRaises(ValueError):
                    package_root(package)
        with archive(missing=True) as package:
            with self.assertRaises(ValueError):
                package_root(package)

    def test_rejects_symlinks(self):
        link = zipfile.ZipInfo('package/link')
        link.external_attr = (stat.S_IFLNK | 0o777) << 16
        with archive([link]) as package:
            with self.assertRaises(ValueError):
                package_root(package)


if __name__ == '__main__':
    unittest.main()
