from odoo.modules.module import get_resource_path
from odoo.tools import convert_file, convert_xml_import, file_open


def x_load(env, module, *path):
    convert_file(env, module, "/".join(path), {}, mode="init")


def x_load_lent(env):
    convert_file(env, "lent_data", "security/ir.model.access-lent.csv", {}, mode="init")
    convert_file(env=env, module="lent_data", filename="extra/badges.xml", idref={}, mode="init")
    x_load(env, "lent_data", "test", "minimal.xml")
    with file_open("lent_data/extra/notes.xml", "rb") as notes:
        convert_xml_import(env, "lent_data", notes, {}, mode="init")
    with open(get_resource_path("lent_data", "extra", "views.xml"), "rb") as views:
        convert_xml_import(env, "lent_data", views, {}, mode="init")
